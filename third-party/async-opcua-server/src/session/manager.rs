use opcua_types::admission::{DecodeScope, Decoded};
use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicU32, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};

use opcua_core::{comms::secure_channel::SecureChannel, trace_read_lock, trace_write_lock};
use opcua_crypto::{random, CertificateStore, SecurityPolicy};
use parking_lot::RwLock;
use tokio::sync::Notify;
use tracing::{error, info};

use crate::{identity_token::IdentityToken, info::ServerInfo};
use opcua_types::{
    ActivateSessionRequest, ActivateSessionResponse, ByteString, CloseSessionRequest,
    CloseSessionResponse, CreateSessionRequest, CreateSessionResponse, Error, NodeId,
    ResponseHeader, SignatureData, StatusCode,
};

use super::{instance::Session, message_handler::MessageHandler};

static NEXT_SESSION_ID: AtomicU32 = AtomicU32::new(1);

pub(super) fn next_session_id() -> (NodeId, u32) {
    // Session id will be a string identifier
    let session_id = NEXT_SESSION_ID.fetch_add(1, Ordering::Relaxed);
    (NodeId::new(1, session_id), session_id)
}

/// Manages all sessions on the server.
pub struct SessionManager {
    sessions: HashMap<NodeId, Arc<RwLock<Session>>>,
    info: Arc<ServerInfo>,
    notify: Arc<Notify>,
}

impl SessionManager {
    pub(crate) fn new(info: Arc<ServerInfo>, notify: Arc<Notify>) -> Self {
        Self {
            sessions: Default::default(),
            info,
            notify,
        }
    }

    /// Get a session by its authentication token.
    pub fn find_by_token(&self, authentication_token: &NodeId) -> Option<Arc<RwLock<Session>>> {
        Self::find_by_token_int(&self.sessions, authentication_token)
    }

    fn find_by_token_int(
        sessions: &HashMap<NodeId, Arc<RwLock<Session>>>,
        authentication_token: &NodeId,
    ) -> Option<Arc<RwLock<Session>>> {
        sessions
            .iter()
            .find(|(_, s)| s.read().authentication_token.as_ref() == authentication_token)
            .map(|p| p.1.clone())
    }

    pub(crate) fn create_session(
        &mut self,
        channel: &mut SecureChannel,
        certificate_store: &RwLock<CertificateStore>,
        request: &CreateSessionRequest,
    ) -> Result<Decoded<CreateSessionResponse>, StatusCode> {
        let scope = DecodeScope::new(&self.info.allocation_budget);
        if self.sessions.len() >= self.info.config.limits.max_sessions {
            return Err(StatusCode::BadTooManySessions);
        }

        // TODO: Auditing and diagnostics.
        let endpoints = self
            .info
            .new_endpoint_descriptions(request.endpoint_url.as_ref(), &scope)?;
        // TODO request.endpoint_url should match hostname of server application certificate
        // Find matching end points for this url
        if request.endpoint_url.is_empty() {
            error!("Create session was passed an null endpoint url");
            return Err(StatusCode::BadTcpEndpointUrlInvalid);
        }

        let Some(endpoints) = endpoints else {
            return Err(StatusCode::BadTcpEndpointUrlInvalid);
        };

        let security_policy = channel.security_policy();

        if !matches!(security_policy, SecurityPolicy::None)
            && request.client_nonce.len() < self.info.config.session_nonce_length
        {
            error!("Create session was passed a client nonce that is too short, expected at least {} bytes, got {}", 
                self.info.config.session_nonce_length, request.client_nonce.len()
            );
            return Err(StatusCode::BadNonceInvalid);
        }

        let client_certificate = if security_policy != SecurityPolicy::None {
            let cert =
                opcua_crypto::X509::from_byte_string(&request.client_certificate, scope.child()?)?;
            let store = trace_read_lock!(certificate_store);
            store.validate_application_instance_cert(
                &cert,
                security_policy,
                None,
                Some(request.client_description.application_uri.as_ref()),
            )?;
            Some(cert)
        } else {
            None
        };

        let session_timeout = self
            .info
            .config
            .max_session_timeout_ms
            .min(request.requested_session_timeout.floor() as u64);
        let max_request_message_size = self.info.config.limits.max_message_size as u32;

        let server_signature = if security_policy != SecurityPolicy::None {
            let pkey = self
                .info
                .server_pkey
                .as_ref()
                .ok_or(StatusCode::BadCertificateInvalid)?;
            scope.adopt(opcua_crypto::create_signature_data(
                pkey,
                scope.child()?,
                security_policy,
                request.client_certificate.as_ref(),
                request.client_nonce.as_ref(),
            )?)?
        } else {
            SignatureData::null()
        };

        let token_scope = DecodeScope::new(&self.info.allocation_budget);
        let mut token_bytes = token_scope.vector::<u8>(32)?;
        token_bytes.resize(32, 0);
        random::bytes(&mut token_bytes);
        let authentication_token = opcua_types::session::SessionAuthenticationToken::from(
            token_scope.finish(NodeId::new(0, ByteString::from(token_bytes))),
        );
        let mut nonce_bytes = scope.vector::<u8>(self.info.config.session_nonce_length)?;
        nonce_bytes.resize(self.info.config.session_nonce_length, 0);
        random::bytes(&mut nonce_bytes);
        let server_nonce = ByteString::from(nonce_bytes);
        let server_certificate = self
            .info
            .server_certificate
            .as_ref()
            .map(|certificate| ByteString::copy_from(certificate.as_der(), &scope))
            .transpose()?
            .unwrap_or_default();
        let server_endpoints = Some(endpoints);

        let session = Session::create(
            &self.info,
            authentication_token.clone(),
            channel.secure_channel_id(),
            session_timeout,
            max_request_message_size,
            request.max_response_message_size,
            &request.endpoint_url,
            security_policy,
            IdentityToken::None,
            client_certificate,
            &server_nonce,
            &request.session_name,
            &request.client_description,
            channel.security_mode(),
        )?;
        let session_id = session.session_id().clone();
        let response = CreateSessionResponse {
            response_header: ResponseHeader::new_good(&request.request_header),
            session_id: session_id.clone(),
            authentication_token: authentication_token.clone(),
            revised_session_timeout: session_timeout as f64,
            server_nonce,
            server_certificate,
            server_endpoints,
            server_software_certificates: None,
            server_signature,
            max_request_message_size,
        };
        let retained = Decoded::cloned(&response, scope)?;
        drop(response);
        info!("Created new session with ID {}", session.session_id());

        self.sessions
            .insert(session_id.clone(), Arc::new(RwLock::new(session)));

        // Increment metrics.
        self.info
            .diagnostics
            .set_current_session_count(self.sessions.len() as u32);
        self.info.diagnostics.inc_session_count();

        self.notify.notify_waiters();

        Ok(retained)
    }

    fn verify_client_signature(
        security_policy: SecurityPolicy,
        info: &ServerInfo,
        session: &Session,
        client_signature: &SignatureData,
    ) -> Result<(), Error> {
        if let Some(client_certificate) = session.client_certificate() {
            if let Some(ref server_certificate) = info.server_certificate {
                opcua_crypto::verify_signature_data(
                    client_signature,
                    opcua_types::admission::DecodeScope::new(&info.allocation_budget),
                    security_policy,
                    client_certificate,
                    server_certificate,
                    session.session_nonce().as_ref(),
                )?;
                Ok(())
            } else {
                Err(Error::new(
                    StatusCode::BadUnexpectedError,
                    "Client signature verification failed, server has no server certificate",
                ))
            }
        } else {
            Err(Error::new(
                StatusCode::BadUnexpectedError,
                "Client signature verification failed, session has no client certificate",
            ))
        }
    }

    pub(crate) fn expire_session(
        &mut self,
        id: &NodeId,
    ) -> Option<(
        Arc<RwLock<Session>>,
        super::instance::SessionContinuationRetirement,
    )> {
        let session = self.sessions.remove(id)?;
        self.info
            .diagnostics
            .set_current_session_count(self.sessions.len() as u32);
        self.info.diagnostics.inc_session_timeout_count();

        info!("Session {id} has expired, removing it from the session map. Subscriptions will remain until they individually expire");

        let retired = { session.write().close() };
        Some((session, retired))
    }

    pub(crate) fn check_session_expiry(&self) -> (Instant, Vec<NodeId>) {
        let now = Instant::now();
        let mut expired = Vec::new();
        let mut expiry = now + Duration::from_millis(self.info.config.max_session_timeout_ms);
        for (id, session) in &self.sessions {
            let deadline = session.read().deadline();
            if deadline < now {
                expired.push(id.clone());
            } else if deadline < expiry {
                expiry = deadline;
            }
        }

        (expiry, expired)
    }
}

// This is a non-self method to avoid holding the manager
// across an await point.
pub(crate) async fn close_session(
    mgr_lck: &RwLock<SessionManager>,
    channel: &mut SecureChannel,
    handler: &mut MessageHandler,
    request: &CloseSessionRequest,
) -> Result<CloseSessionResponse, StatusCode> {
    let (session, id, token, retired) = {
        let mut mgr = trace_write_lock!(mgr_lck);
        let Some(session) = mgr.find_by_token(request.request_header.authentication_token.as_ref())
        else {
            return Err(StatusCode::BadSessionIdInvalid);
        };
        let (id, token, session_id) = {
            let session = trace_read_lock!(session);
            let id = session.session_id_numeric();
            let token = session.user_token().cloned();

            let secure_channel_id = channel.secure_channel_id();
            if !session.is_activated() && session.secure_channel_id() != secure_channel_id {
                error!("close_session rejected, secure channel id {} for inactive session does not match one used to create session, {}", secure_channel_id, session.secure_channel_id());
                return Err(StatusCode::BadSecureChannelIdInvalid);
            }
            let session_id = session.session_id().clone();
            (id, token, session_id)
        };

        info!("Closed session with ID {}", session_id);
        let session = mgr
            .sessions
            .remove(&session_id)
            .ok_or(StatusCode::BadSessionIdInvalid)?;
        let retired = { session.write().close() };
        mgr.info
            .diagnostics
            .set_current_session_count(mgr.sessions.len() as u32);
        (session, id, token, retired)
    };
    retired.retire();

    if request.delete_subscriptions {
        if let Some(token) = token {
            handler
                .delete_session_subscriptions(id, session, token)
                .await;
        }
        // The token might be None if the session was never activated. No need to delete subscriptions in that case.
    }

    Ok(CloseSessionResponse {
        response_header: ResponseHeader::new_good(&request.request_header),
    })
}

pub(crate) async fn activate_session(
    mgr_lck: &RwLock<SessionManager>,
    channel: &mut SecureChannel,
    request: &ActivateSessionRequest,
    handler: &mut MessageHandler,
) -> Result<Decoded<ActivateSessionResponse>, StatusCode> {
    let security_policy = channel.security_policy();
    let security_mode = channel.security_mode();
    let secure_channel_id = channel.secure_channel_id();
    let (endpoint_url, session_nonce, session_lck, info) = {
        let mgr = trace_read_lock!(mgr_lck);
        let Some(session_lck) =
            mgr.find_by_token(request.request_header.authentication_token.as_ref())
        else {
            return Err(StatusCode::BadSessionIdInvalid);
        };

        let (endpoint_url, session_nonce) = {
            let session = trace_read_lock!(session_lck);
            session.validate_timed_out()?;

            let endpoint_url = Decoded::cloned(
                session.endpoint_url(),
                DecodeScope::new(&mgr.info.allocation_budget),
            )?;

            if !mgr.info.endpoint_exists(
                endpoint_url.as_ref().as_ref(),
                security_policy,
                security_mode,
            ) {
                error!("activate_session, Endpoint dues not exist for requested url & mode {}, {:?} / {:?}",
                endpoint_url.as_ref(), security_policy, security_mode);
                return Err(StatusCode::BadTcpEndpointUrlInvalid);
            }

            if security_policy != SecurityPolicy::None {
                SessionManager::verify_client_signature(
                    security_policy,
                    &mgr.info,
                    &session,
                    &request.client_signature,
                )?;
            }
            (
                endpoint_url,
                Decoded::cloned(
                    session.session_nonce(),
                    DecodeScope::new(&mgr.info.allocation_budget),
                )?,
            )
        };
        (endpoint_url, session_nonce, session_lck, mgr.info.clone())
    };

    // Session nonces use the Session profile even when the SecureChannel policy is None.
    let nonce = opcua_types::session::SessionNonce::generate(
        info.config.session_nonce_length,
        random::bytes,
    )?;
    let nonce_scope = DecodeScope::new(&info.allocation_budget);
    nonce_scope.reserve_array::<u8>(nonce.as_ref().len())?;
    let server_nonce = nonce_scope.finish(ByteString::from(nonce.as_ref()));

    let user_token = info
        .authenticate_endpoint(
            request,
            endpoint_url.as_ref().as_ref(),
            security_policy,
            security_mode,
            request.user_identity_token.clone(),
            &session_nonce,
        )
        .await?;

    let session_id = session_lck.read().session_id_numeric();
    let previous_namespaces = channel.context().namespaces().clone();
    let namespaces = handler
        .get_namespaces_for_user(
            Arc::clone(&session_lck),
            session_id,
            user_token.clone(),
            previous_namespaces,
        )
        .map_err(|error| error.status())?;
    let response = {
        let mut session = trace_write_lock!(session_lck);
        session.validate_timed_out()?;

        if !session.is_activated() && session.secure_channel_id() != secure_channel_id {
            error!("activate session, rejected secure channel id {} for inactive session does not match one used to create session, {}", secure_channel_id, session.secure_channel_id());
            return Err(StatusCode::BadSecureChannelIdInvalid);
        } else {
            // TODO additional secure channel validation here for client certificate and user identity
            //  token
        }

        // TODO: If the user identity changed here, we need to re-check permissions for any created monitored items.
        // It may be possible to just create a "fake" UserAccessLevel for each monitored item and pass it to the auth manager.
        // The standard also mentions that a server may need to
        // "Tear down connections to an underlying system and re-establish them using the new credentials". We need some way to
        // handle this eventuality, perhaps a dedicated node-manager endpoint that can be called here.
        // All locale backing is prepared in the original domain before either namespace or activation publication.
        let locales = Decoded::cloned(
            &request.locale_ids,
            DecodeScope::new(&info.allocation_budget),
        )?;
        // Prepare output backing before either channel or Session publication can change.
        let response_scope = DecodeScope::new(&info.allocation_budget);
        let response = ActivateSessionResponse {
            response_header: ResponseHeader::new_good(&request.request_header),
            server_nonce: opcua_types::admission::cloning::AdmittedClone::try_clone(
                server_nonce.as_ref(),
                &response_scope,
            )?,
            results: None,
            diagnostic_infos: None,
        };
        let response = response_scope.finish(response);
        // Namespace admission and publication must succeed before marking the session active.
        channel
            .set_namespaces(namespaces.clone())
            .map_err(|error| error.status())?;
        session
            .activate(
                locales,
                server_nonce,
                namespaces,
                secure_channel_id,
                IdentityToken::from(request.user_identity_token.clone()),
                user_token.clone(),
            )
            .map_err(|error| error.status())?;
        response
    };

    // TODO: Audit

    Ok(response)
}

#[cfg(test)]
#[path = "manager/namespace_tests.rs"]
mod namespace_tests;
