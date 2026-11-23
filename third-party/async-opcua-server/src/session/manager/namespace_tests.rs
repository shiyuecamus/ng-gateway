//! Actual ActivateSession refusal/recovery under the original aggregate namespace domain.

use super::*;
use crate::{
    diagnostics::namespace::NamespaceMetadata, node_manager::memory::simple_node_manager,
    ServerBuilder,
};
use opcua_core::comms::secure_channel::Role;
use std::{
    path::PathBuf,
    time::{SystemTime, UNIX_EPOCH},
};

/// Resource refusal must leave the actual native session inactive and permit a later valid retry.
#[tokio::test]
async fn native_namespace_cache_activation_refusal_is_inactive_and_recovers(
) -> Result<(), Box<dyn std::error::Error>> {
    let stamp = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
    let path: PathBuf =
        std::env::temp_dir().join(format!("ng-native-namespace-activation-{stamp}"));
    let (server, handle) = ServerBuilder::new_anonymous(
        "namespace activation quota",
        ng_gateway_runtime::admission::ByteBudget::try_new(
            ng_gateway_runtime::admission::ByteBudget::control_bytes()
                .expect("test root layout")
                .checked_add(opcua_types::ContextOwned::DEFAULT_ALLOCATION_BYTES)
                .expect("test quota total"),
        )
        .expect("server fixture root admission"),
    )
    .application_uri("urn:namespace-activation-server")
    .pki_dir(&path)
    .create_sample_keypair(false)
    .host("127.0.0.1")
    .port(48555)
    .with_node_manager(simple_node_manager(
        NamespaceMetadata {
            namespace_uri: "urn:namespace-activation".into(),
            ..Default::default()
        },
        "namespace quota",
    ))
    .build()
    .map_err(std::io::Error::other)?;
    let info = Arc::clone(handle.info());
    let budget = info.allocation_budget.clone();
    assert!(ng_gateway_runtime::admission::ByteBudget::is_same_domain(
        &budget,
        handle.type_tree().read().namespaces().allocation_budget()
    ));
    let certificates = Arc::new(RwLock::new(CertificateStore::new(&path, {
        let root =
            ng_gateway_runtime::admission::ByteBudget::control_bytes().expect("test root layout");
        ng_gateway_runtime::admission::ByteBudget::try_new(
            root.checked_add(opcua_types::ContextOwned::DEFAULT_ALLOCATION_BYTES)
                .expect("test quota total"),
        )
        .expect("test budget admission")
    })));
    let context = Arc::new(RwLock::new(info.initial_encoding_context()));
    let mut channel = SecureChannel::new(Arc::clone(&certificates), Role::Server, context);
    channel.set_secure_channel_id(71);
    let endpoint = format!("{}/", info.base_endpoint());
    let created = handle.session_manager().write().create_session(
        &mut channel,
        &certificates,
        &CreateSessionRequest {
            endpoint_url: endpoint.into(),
            requested_session_timeout: 60000.0,
            ..Default::default()
        },
    )?;
    let session = handle
        .session_manager()
        .read()
        .find_by_token(created.authentication_token.as_ref())
        .ok_or("created session disappeared")?;
    let request = ActivateSessionRequest {
        request_header: opcua_types::RequestHeader {
            authentication_token: created.authentication_token.clone(),
            ..Default::default()
        },
        ..Default::default()
    };
    let mut handler = MessageHandler::new(
        Arc::clone(&info),
        handle.node_managers().clone(),
        Arc::clone(handle.subscriptions()),
    );
    let occupied = budget
        .reserve(budget.limit() - budget.used_bytes())
        .ok_or("test quota fill failed")?;
    let result = activate_session(
        handle.session_manager(),
        &mut channel,
        &request,
        &mut handler,
    )
    .await;
    assert!(matches!(result, Err(StatusCode::BadEncodingLimitsExceeded)));
    assert!(!session.read().is_activated());
    assert_eq!(
        channel
            .context()
            .namespaces()
            .get_index("urn:namespace-activation"),
        None
    );
    assert_eq!(budget.used_bytes(), budget.limit());
    drop(occupied);
    let response = activate_session(
        handle.session_manager(),
        &mut channel,
        &request,
        &mut handler,
    )
    .await?;
    assert!(response.response_header.service_result.is_good());
    assert!(session.read().is_activated());
    assert!(channel
        .context()
        .namespaces()
        .get_index("urn:namespace-activation")
        .is_some());
    drop(response);
    drop(handler);
    drop(request);
    drop(created);
    drop(session);
    drop(channel);
    drop(certificates);
    drop(info);
    drop(handle);
    drop(server);
    assert_eq!(
        budget.used_bytes(),
        ng_gateway_runtime::admission::ByteBudget::control_bytes().expect("root layout")
    );
    if path.is_dir() {
        std::fs::remove_dir_all(path)?;
    }
    Ok(())
}

/// The actual CreateSession producer retains wire description bytes after its reply is gone.
#[tokio::test]
async fn actual_created_session_description_keeps_credit_and_expired_activity_never_revives(
) -> Result<(), Box<dyn std::error::Error>> {
    let stamp = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
    let directory = std::env::temp_dir().join(format!("ng-session-description-owner-{stamp}"));
    let (server, handle) = ServerBuilder::new_anonymous(
        "retained description",
        ng_gateway_runtime::admission::ByteBudget::try_new(
            ng_gateway_runtime::admission::ByteBudget::control_bytes()
                .expect("test root layout")
                .checked_add(opcua_types::ContextOwned::DEFAULT_ALLOCATION_BYTES)
                .expect("test quota total"),
        )
        .expect("server fixture root admission"),
    )
    .application_uri("urn:ng:retained-session-description")
    .pki_dir(&directory)
    .create_sample_keypair(false)
    .host("127.0.0.1")
    .port(48556)
    .build()
    .map_err(std::io::Error::other)?;
    let info = Arc::clone(handle.info());
    let budget = info.allocation_budget.clone();
    let certificates = Arc::new(RwLock::new(CertificateStore::new(
        &directory,
        budget.clone(),
    )));
    let context = Arc::new(RwLock::new(info.initial_encoding_context()));
    let mut channel = SecureChannel::new(Arc::clone(&certificates), Role::Server, context);
    channel.set_secure_channel_id(72);
    let baseline = budget.used_bytes();
    let request = CreateSessionRequest {
        endpoint_url: format!("{}/", info.base_endpoint()).into(),
        requested_session_timeout: 1.0,
        session_name: "retained-session".into(),
        client_description: opcua_types::ApplicationDescription {
            application_name: opcua_types::LocalizedText {
                locale: opcua_types::UAString::null(),
                text: "d".repeat(32768).into(),
            },
            ..Default::default()
        },
        ..Default::default()
    };
    let response =
        handle
            .session_manager()
            .write()
            .create_session(&mut channel, &certificates, &request)?;
    let id = response.session_id.clone();
    let token_observer = response.authentication_token.clone();
    let session = handle
        .session_manager()
        .read()
        .find_by_token(response.authentication_token.as_ref())
        .ok_or("actual created Session missing")?;
    assert!(
        std::ptr::eq(
            token_observer.as_ref(),
            session.read().authentication_token.as_ref()
        ),
        "CreateSession response copied the stored authentication credential"
    );
    assert_eq!(
        session.read().session_nonce().as_ref().len(),
        info.config.session_nonce_length
    );
    drop(response);
    assert!(
        budget.used_bytes() >= baseline + 32768,
        "wire application description escaped original-domain retention"
    );
    let deadline = session.read().deadline();
    tokio::time::sleep(Duration::from_millis(3)).await;
    for _ in 0..2 {
        assert_eq!(
            session.read().validate_timed_out(),
            Err(StatusCode::BadSessionIdInvalid)
        );
        assert_eq!(
            session.read().deadline(),
            deadline,
            "rejected activity revived the expired Session"
        );
    }
    let stored = handle
        .session_manager()
        .write()
        .sessions
        .remove(&id)
        .ok_or("stored Session missing")?;
    drop(stored);
    assert!(
        budget.used_bytes() >= baseline + 32768,
        "actual last Session observer returned its description credit early"
    );
    drop(session);
    assert!(
        budget.used_bytes() > baseline,
        "credential observer returned original backing credit early"
    );
    drop(token_observer);
    assert_eq!(budget.used_bytes(), baseline);
    let before = handle.session_manager().read().sessions.len();
    let full = budget
        .reserve(budget.limit() - budget.used_bytes())
        .ok_or("fill original domain")?;
    let refused =
        handle
            .session_manager()
            .write()
            .create_session(&mut channel, &certificates, &request);
    assert!(matches!(
        refused,
        Err(StatusCode::BadEncodingLimitsExceeded)
    ));
    assert_eq!(
        handle.session_manager().read().sessions.len(),
        before,
        "failed metadata admission published a Session"
    );
    drop(full);
    drop(request);
    drop(channel);
    drop(certificates);
    drop(info);
    drop(handle);
    drop(server);
    assert_eq!(
        budget.used_bytes(),
        ng_gateway_runtime::admission::ByteBudget::control_bytes().expect("root layout")
    );
    if directory.is_dir() {
        std::fs::remove_dir_all(directory)?;
    }
    Ok(())
}

/// Actual activation retains accepted locales, refuses original quota and retires replaced backing.
#[tokio::test]
async fn actual_activation_locale_retention_refusal_and_replacement_use_original_domain(
) -> Result<(), Box<dyn std::error::Error>> {
    let stamp = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
    let directory = std::env::temp_dir().join(format!("ng-session-locale-owner-{stamp}"));
    let (server, handle) = ServerBuilder::new_anonymous(
        "retained locales",
        ng_gateway_runtime::admission::ByteBudget::try_new(
            ng_gateway_runtime::admission::ByteBudget::control_bytes()
                .expect("test root layout")
                .checked_add(opcua_types::ContextOwned::DEFAULT_ALLOCATION_BYTES)
                .expect("test quota total"),
        )
        .expect("server fixture root admission"),
    )
    .application_uri("urn:ng:retained-locales")
    .pki_dir(&directory)
    .create_sample_keypair(false)
    .host("127.0.0.1")
    .port(48557)
    .build()
    .map_err(std::io::Error::other)?;
    let info = Arc::clone(handle.info());
    let budget = info.allocation_budget.clone();
    let certificates = Arc::new(RwLock::new(CertificateStore::new(
        &directory,
        budget.clone(),
    )));
    let context = Arc::new(RwLock::new(info.initial_encoding_context()));
    let mut channel = SecureChannel::new(Arc::clone(&certificates), Role::Server, context);
    channel.set_secure_channel_id(73);
    let created = handle.session_manager().write().create_session(
        &mut channel,
        &certificates,
        &CreateSessionRequest {
            endpoint_url: format!("{}/", info.base_endpoint()).into(),
            requested_session_timeout: 60000.0,
            ..Default::default()
        },
    )?;
    let session = handle
        .session_manager()
        .read()
        .find_by_token(created.authentication_token.as_ref())
        .ok_or("created Session missing")?;
    let mut request = ActivateSessionRequest {
        request_header: opcua_types::RequestHeader {
            authentication_token: created.authentication_token.clone(),
            ..Default::default()
        },
        locale_ids: Some(vec![opcua_types::UAString::from("en-US"); 4096]),
        ..Default::default()
    };
    drop(created);
    let baseline = budget.used_bytes();
    let mut handler = MessageHandler::new(
        Arc::clone(&info),
        handle.node_managers().clone(),
        Arc::clone(handle.subscriptions()),
    );
    let response = activate_session(
        handle.session_manager(),
        &mut channel,
        &request,
        &mut handler,
    )
    .await?;
    assert!(response.response_header.service_result.is_good());
    drop(response);
    let retained = budget.used_bytes();
    assert!(
        retained >= baseline + 4096 * 5,
        "accepted wire locale backing escaped original-domain admission"
    );
    let nonce = session.read().session_nonce().clone();
    request.locale_ids = None;
    let full = budget
        .reserve(budget.limit() - retained)
        .ok_or("fill original locale domain")?;
    let result = activate_session(
        handle.session_manager(),
        &mut channel,
        &request,
        &mut handler,
    )
    .await;
    assert!(matches!(result, Err(StatusCode::BadEncodingLimitsExceeded)));
    assert_eq!(
        session.read().session_nonce(),
        &nonce,
        "resource refusal changed the live activation nonce"
    );
    assert_eq!(budget.used_bytes(), budget.limit());
    drop(full);
    let response = activate_session(
        handle.session_manager(),
        &mut channel,
        &request,
        &mut handler,
    )
    .await?;
    assert!(response.response_header.service_result.is_good());
    drop(response);
    assert!(
        budget.used_bytes() + 4096 * 5 <= retained,
        "replaced locale backing retained capacity credit without a live owner"
    );
    drop(nonce);
    drop(handler);
    drop(request);
    drop(channel);
    drop(certificates);
    drop(info);
    drop(handle);
    drop(server);
    assert!(
        budget.used_bytes()
            > ng_gateway_runtime::admission::ByteBudget::control_bytes().expect("root layout"),
        "live original Session observer returned intrinsic metadata credit early"
    );
    drop(session);
    assert_eq!(
        budget.used_bytes(),
        ng_gateway_runtime::admission::ByteBudget::control_bytes().expect("root layout")
    );
    if directory.is_dir() {
        std::fs::remove_dir_all(directory)?;
    }
    Ok(())
}

/// Actual Session retention must refuse a new continuation when its original domain is full.
#[tokio::test]
async fn actual_session_continuation_full_quota_refusal_never_publishes_retained_payload(
) -> Result<(), Box<dyn std::error::Error>> {
    let stamp = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
    let directory = std::env::temp_dir().join(format!("ng-session-continuation-owner-{stamp}"));
    let (server, handle) = ServerBuilder::new_anonymous(
        "continuation retention",
        ng_gateway_runtime::admission::ByteBudget::try_new(
            ng_gateway_runtime::admission::ByteBudget::control_bytes()
                .expect("test root layout")
                .checked_add(opcua_types::ContextOwned::DEFAULT_ALLOCATION_BYTES)
                .expect("test quota total"),
        )
        .expect("server fixture root admission"),
    )
    .application_uri("urn:ng:continuation-retention")
    .pki_dir(&directory)
    .create_sample_keypair(false)
    .host("127.0.0.1")
    .port(48558)
    .build()
    .map_err(std::io::Error::other)?;
    let info = Arc::clone(handle.info());
    let budget = info.allocation_budget.clone();
    let certificates = Arc::new(RwLock::new(CertificateStore::new(
        &directory,
        budget.clone(),
    )));
    let context = Arc::new(RwLock::new(info.initial_encoding_context()));
    let mut channel = SecureChannel::new(Arc::clone(&certificates), Role::Server, context);
    channel.set_secure_channel_id(74);
    let created = handle.session_manager().write().create_session(
        &mut channel,
        &certificates,
        &CreateSessionRequest {
            endpoint_url: format!("{}/", info.base_endpoint()).into(),
            requested_session_timeout: 60_000.0,
            ..Default::default()
        },
    )?;
    let session = handle
        .session_manager()
        .read()
        .find_by_token(created.authentication_token.as_ref())
        .ok_or("created Session missing")?;
    drop(created);
    let key = opcua_types::ByteString::from(vec![0x75; 16]);
    let scope = opcua_types::admission::DecodeScope::new(&budget);
    let mut bytes = scope.vector::<u8>(8192)?;
    bytes.resize(8192, 0xa5);
    let point =
        crate::session::continuation_points::ContinuationPoint::try_from(scope.finish(bytes))?;
    let full = budget
        .reserve(budget.limit() - budget.used_bytes())
        .ok_or("fill original continuation domain")?;
    let refused = session
        .write()
        .history_continuation_points
        .insert(&key, point);
    assert!(
        refused.is_err(),
        "actual Session stored new continuation metadata at full original quota"
    );
    assert!(
        session
            .write()
            .history_continuation_points
            .remove(key.as_ref())
            .is_none(),
        "failed continuation admission published a retrievable payload"
    );
    let mut refused = refused
        .err()
        .ok_or("full domain did not return the refused provider owner")?;
    assert_eq!(refused.status, StatusCode::BadEncodingLimitsExceeded);
    let point = refused
        .value
        .take()
        .ok_or("refused provider owner disappeared")?;
    drop(full);
    let accepted = {
        session
            .write()
            .history_continuation_points
            .insert(&key, point)
    };
    if let Err(refused) = accepted {
        return Err(format!(
            "released quota did not recover the actual registry: {}",
            refused.status
        )
        .into());
    }
    let retired = {
        session
            .write()
            .history_continuation_points
            .remove(key.as_ref())
    };
    assert!(retired.is_some());
    drop(retired);
    drop(refused);
    drop(key);
    drop(channel);
    drop(certificates);
    drop(info);
    drop(handle);
    drop(server);
    drop(session);
    assert_eq!(
        budget.used_bytes(),
        ng_gateway_runtime::admission::ByteBudget::control_bytes().expect("root layout")
    );
    if directory.is_dir() {
        std::fs::remove_dir_all(directory)?;
    }
    Ok(())
}

struct ContinuationRetirementProbe {
    handle: std::sync::Weak<crate::ServerHandle>,
    session: std::sync::Weak<RwLock<crate::session::instance::Session>>,
    observed: Arc<std::sync::atomic::AtomicU8>,
}

impl Drop for ContinuationRetirementProbe {
    fn drop(&mut self) {
        let manager_unlocked = self
            .handle
            .upgrade()
            .is_some_and(|handle| handle.session_manager().try_write().is_some());
        let session_unlocked = self
            .session
            .upgrade()
            .is_some_and(|session| session.try_write().is_some());
        self.observed.store(
            u8::from(manager_unlocked) | (u8::from(session_unlocked) << 1),
            std::sync::atomic::Ordering::SeqCst,
        );
    }
}

/// Exercise actual accepted/rejected/released/closed/expired Session state and reentrant captures.
#[tokio::test]
async fn actual_continuation_refusal_release_close_and_expiry_retire_captures_outside_both_locks(
) -> Result<(), Box<dyn std::error::Error>> {
    let stamp = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
    let directory = std::env::temp_dir().join(format!("ng-continuation-retirement-{stamp}"));
    let (server, handle) = ServerBuilder::new_anonymous(
        "continuation retirement",
        ng_gateway_runtime::admission::ByteBudget::try_new(
            ng_gateway_runtime::admission::ByteBudget::control_bytes()
                .expect("test root layout")
                .checked_add(opcua_types::ContextOwned::DEFAULT_ALLOCATION_BYTES)
                .expect("test quota total"),
        )
        .expect("server fixture root admission"),
    )
    .application_uri("urn:ng:continuation-retirement")
    .pki_dir(&directory)
    .create_sample_keypair(false)
    .host("127.0.0.1")
    .port(48559)
    .build()
    .map_err(std::io::Error::other)?;
    let handle = Arc::new(handle);
    let info = Arc::clone(handle.info());
    let budget = info.allocation_budget.clone();
    let certificates = Arc::new(RwLock::new(CertificateStore::new(
        &directory,
        budget.clone(),
    )));
    let context = Arc::new(RwLock::new(info.initial_encoding_context()));
    let mut channel = SecureChannel::new(Arc::clone(&certificates), Role::Server, context);
    channel.set_secure_channel_id(75);
    let created = handle.session_manager().write().create_session(
        &mut channel,
        &certificates,
        &CreateSessionRequest {
            endpoint_url: format!("{}/", info.base_endpoint()).into(),
            requested_session_timeout: 60_000.0,
            ..Default::default()
        },
    )?;
    let id = created.session_id.clone();
    let session = handle
        .session_manager()
        .read()
        .find_by_token(created.authentication_token.as_ref())
        .ok_or("created Session missing")?;
    drop(created);
    let make_point = |observed: &Arc<std::sync::atomic::AtomicU8>| {
        crate::session::continuation_points::ContinuationPoint::try_from(
            opcua_types::admission::DecodeScope::new(&budget).finish(ContinuationRetirementProbe {
                handle: Arc::downgrade(&handle),
                session: Arc::downgrade(&session),
                observed: Arc::clone(observed),
            }),
        )
    };
    let key = opcua_types::ByteString::from(vec![0x67; 6]);
    let first = Arc::new(std::sync::atomic::AtomicU8::new(0));
    let point = make_point(&first)?;
    let accepted = {
        session
            .write()
            .history_continuation_points
            .insert(&key, point)
    };
    if let Err(error) = accepted {
        return Err(format!("initial continuation refused: {}", error.status).into());
    }
    let refused_observer = Arc::new(std::sync::atomic::AtomicU8::new(0));
    let point = make_point(&refused_observer)?;
    let other = opcua_types::ByteString::from(vec![0x68; 6]);
    let full = budget
        .reserve(budget.limit() - budget.used_bytes())
        .ok_or("fill original domain")?;
    let refused = {
        let _manager = handle.session_manager().write();
        session
            .write()
            .history_continuation_points
            .insert(&other, point)
    };
    assert_eq!(
        refused_observer.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "quota refusal destroyed a custom capture before returning its owner"
    );
    let refused = refused
        .err()
        .ok_or("full original domain accepted continuation")?;
    assert_eq!(refused.status, StatusCode::BadEncodingLimitsExceeded);
    drop(refused);
    assert_eq!(
        refused_observer.load(std::sync::atomic::Ordering::SeqCst),
        3
    );
    drop(full);
    let removed = {
        session
            .write()
            .history_continuation_points
            .remove(key.as_ref())
    };
    assert!(removed.is_some());
    drop(removed);
    assert_eq!(first.load(std::sync::atomic::Ordering::SeqCst), 3);

    let close_observer = Arc::new(std::sync::atomic::AtomicU8::new(0));
    let point = make_point(&close_observer)?;
    let accepted = {
        session
            .write()
            .history_continuation_points
            .insert(&key, point)
    };
    if let Err(error) = accepted {
        return Err(format!("close fixture continuation refused: {}", error.status).into());
    }
    let full = budget
        .reserve(budget.limit() - budget.used_bytes())
        .ok_or("fill close domain")?;
    let retirement = {
        let _manager = handle.session_manager().write();
        session.write().close()
    };
    assert_eq!(close_observer.load(std::sync::atomic::Ordering::SeqCst), 0);
    retirement.retire();
    assert_eq!(close_observer.load(std::sync::atomic::Ordering::SeqCst), 3);
    drop(full);

    // Expiry uses a different live Session; a closed object cannot be reactivated for cleanup.
    let created = handle.session_manager().write().create_session(
        &mut channel,
        &certificates,
        &CreateSessionRequest {
            endpoint_url: format!("{}/", info.base_endpoint()).into(),
            requested_session_timeout: 60_000.0,
            ..Default::default()
        },
    )?;
    let expiring = handle
        .session_manager()
        .read()
        .find_by_token(created.authentication_token.as_ref())
        .ok_or("expiring Session missing")?;
    let expiry_id = created.session_id.clone();
    drop(created);
    let expiry_observer = Arc::new(std::sync::atomic::AtomicU8::new(0));
    let point = crate::session::continuation_points::ContinuationPoint::try_from(
        opcua_types::admission::DecodeScope::new(&budget).finish(ContinuationRetirementProbe {
            handle: Arc::downgrade(&handle),
            session: Arc::downgrade(&expiring),
            observed: Arc::clone(&expiry_observer),
        }),
    )?;
    let accepted = {
        expiring
            .write()
            .history_continuation_points
            .insert(&key, point)
    };
    if let Err(error) = accepted {
        return Err(format!("expiry fixture continuation refused: {}", error.status).into());
    }
    let full = budget
        .reserve(budget.limit() - budget.used_bytes())
        .ok_or("fill expiry domain")?;
    let (removed, retirement) = { handle.session_manager().write().expire_session(&expiry_id) }
        .ok_or("expiry did not remove the actual Session")?;
    assert_eq!(expiry_observer.load(std::sync::atomic::Ordering::SeqCst), 0);
    retirement.retire();
    assert_eq!(expiry_observer.load(std::sync::atomic::Ordering::SeqCst), 3);
    drop(removed);
    drop(full);
    let closed = { handle.session_manager().write().sessions.remove(&id) };
    drop(closed);
    drop(expiring);
    drop(session);
    drop(key);
    drop(other);
    drop(channel);
    drop(certificates);
    drop(info);
    drop(handle);
    drop(server);
    assert_eq!(
        budget.used_bytes(),
        ng_gateway_runtime::admission::ByteBudget::control_bytes().expect("root layout")
    );
    if directory.is_dir() {
        std::fs::remove_dir_all(directory)?;
    }
    Ok(())
}

/// A real default Server and request context exercise actual metadata dispatch, without a mock.
struct ActualMetadataFixture {
    /// Actual default server, retained through each dispatch.
    server: crate::Server,
    /// Actual node managers and their original domain.
    handle: crate::ServerHandle,
    /// Original Session/principal/namespace request authority.
    context: crate::node_manager::RequestContext,
    /// The same aggregate domain observed by the real dispatcher.
    budget: ng_gateway_runtime::admission::ByteBudget,
    /// Private fixture PKI location, removed after real observers retire.
    directory: std::path::PathBuf,
}

impl ActualMetadataFixture {
    /// Construct the same admitted Session/principal/namespace owners used by native services.
    fn new() -> Result<Self, Box<dyn std::error::Error>> {
        let stamp = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
        let directory = std::env::temp_dir().join(format!(
            "ng-actual-metadata-owner-{}-{stamp}",
            std::process::id()
        ));
        let (server, handle) = ServerBuilder::new_anonymous(
            "actual metadata owner",
            ng_gateway_runtime::admission::ByteBudget::try_new(
                ng_gateway_runtime::admission::ByteBudget::control_bytes()
                    .expect("test root layout")
                    .checked_add(opcua_types::ContextOwned::DEFAULT_ALLOCATION_BYTES)
                    .expect("test quota total"),
            )
            .expect("server fixture root admission"),
        )
        .application_uri("urn:ng:actual-metadata-owner")
        .pki_dir(&directory)
        .create_sample_keypair(false)
        .build()
        .map_err(std::io::Error::other)?;
        let info = Arc::clone(handle.info());
        let budget = info.allocation_budget.clone();
        let namespaces = info.type_tree.read().namespaces().clone();
        let session = Arc::new(RwLock::new(crate::session::instance::Session::create(
            &info,
            opcua_types::session::SessionAuthenticationToken::new(
                &NodeId::new(0, 127_u32),
                &budget,
            )?,
            7,
            60_000,
            65_536,
            65_536,
            &info.base_endpoint().into(),
            opcua_crypto::SecurityPolicy::None,
            crate::identity_token::IdentityToken::ImplicitAnonymous,
            None,
            &opcua_types::ByteString::null(),
            &"actual metadata request".into(),
            &Default::default(),
            opcua_types::MessageSecurityMode::None,
        )?));
        let received_at = std::time::Instant::now();
        let context = crate::node_manager::RequestContext {
            current_node_manager_index: 0,
            namespaces,
            operation_received_at: Some(received_at),
            operation_deadline: Some(received_at + Duration::from_secs(5)),
            session,
            session_id: 7,
            authenticator: Arc::clone(&info.authenticator),
            token: crate::authenticator::UserToken::new(crate::ANONYMOUS_USER_TOKEN_ID, &budget)?,
            type_tree: Arc::clone(&info.type_tree),
            type_tree_getter: Arc::clone(&info.type_tree_getter),
            subscriptions: Arc::clone(handle.subscriptions()),
            info,
        };
        Ok(Self {
            server,
            handle,
            context,
            budget,
            directory,
        })
    }

    /// Retire every actual observer before asserting that the original domain recovers fully.
    fn retire(self) -> Result<(), Box<dyn std::error::Error>> {
        let Self {
            server,
            handle,
            context,
            budget,
            directory,
        } = self;
        drop(context);
        drop(handle);
        drop(server);
        assert_eq!(
            budget.used_bytes(),
            ng_gateway_runtime::admission::ByteBudget::control_bytes().expect("root layout")
        );
        if directory.is_dir() {
            std::fs::remove_dir_all(directory)?;
        }
        Ok(())
    }
}

/// A complete original domain cannot admit new metadata through the real manager dispatch.
#[tokio::test]
async fn actual_external_metadata_full_original_domain_refuses_and_recovers(
) -> Result<(), Box<dyn std::error::Error>> {
    let fixture = ActualMetadataFixture::new()?;
    let id = NodeId::from(opcua_types::ObjectId::ObjectsFolder);
    let references = [(&id, opcua_types::BrowseDescriptionResultMask::all())];
    let metadata = crate::node_manager::resolve_external_references(
        &fixture.context,
        fixture.handle.node_managers(),
        &references,
    )
    .await?;
    assert!(
        metadata.as_slice().iter().any(Option::is_some),
        "the actual standard-node metadata route must be exercised before filling quota"
    );
    drop(metadata);
    let baseline = fixture.budget.used_bytes();
    let full = fixture
        .budget
        .reserve(fixture.budget.limit() - baseline)
        .ok_or("fill original metadata domain")?;
    let refused = crate::node_manager::resolve_external_references(
        &fixture.context,
        fixture.handle.node_managers(),
        &references,
    )
    .await;
    let error = refused.err().ok_or(
        "actual manager dispatch returned newly allocated metadata while original quota was full",
    )?;
    assert_eq!(error.status(), StatusCode::BadEncodingLimitsExceeded);
    drop(error);
    drop(full);
    let recovered = crate::node_manager::resolve_external_references(
        &fixture.context,
        fixture.handle.node_managers(),
        &references,
    )
    .await?;
    assert!(recovered.as_slice().iter().any(Option::is_some));
    drop(recovered);
    assert_eq!(fixture.budget.used_bytes(), baseline);
    fixture.retire()
}

/// Returned variable metadata must keep original credit until its actual final owner retires.
#[tokio::test]
async fn actual_external_metadata_return_retains_original_credit_until_real_drop(
) -> Result<(), Box<dyn std::error::Error>> {
    let fixture = ActualMetadataFixture::new()?;
    let id = NodeId::from(opcua_types::ObjectId::ObjectsFolder);
    let baseline = fixture.budget.used_bytes();
    let metadata = crate::node_manager::resolve_external_references(
        &fixture.context,
        fixture.handle.node_managers(),
        &[(&id, opcua_types::BrowseDescriptionResultMask::all())],
    )
    .await?;
    let value = metadata
        .as_slice()
        .iter()
        .flatten()
        .next()
        .ok_or("actual standard-node metadata is missing")?;
    assert_eq!(value.node_id.node_id, id);
    assert!(!value.browse_name.name.is_null());
    assert!(
        fixture.budget.used_bytes() > baseline,
        "actual returned metadata owns copied backing without original-domain credit"
    );
    drop(metadata);
    assert_eq!(fixture.budget.used_bytes(), baseline);
    fixture.retire()
}

/// Measure actual accounted manager lookup/returned ownership and retirement separately from wire RTT.
#[tokio::test]
#[ignore = "Explicit quiet current-source metadata performance qualification"]
async fn actual_server_metadata_owned_lookup_and_retirement_benchmark(
) -> Result<(), Box<dyn std::error::Error>> {
    let mut fixture = ActualMetadataFixture::new()?;
    let origin = fixture
        .context
        .operation_received_at
        .ok_or("original benchmark receipt missing")?;
    fixture.context.operation_deadline = origin.checked_add(Duration::from_secs(120));
    let node = NodeId::from(opcua_types::ObjectId::ObjectsFolder);
    let baseline = fixture.budget.used_bytes();
    for (count, operations) in [(1_usize, 2048_usize), (16, 512), (128, 128), (1024, 64)] {
        let references = vec![(&node, opcua_types::BrowseDescriptionResultMask::all()); count];
        for _ in 0..8 {
            let output = crate::node_manager::resolve_external_references(
                &fixture.context,
                fixture.handle.node_managers(),
                &references,
            )
            .await?;
            assert_eq!(output.as_slice().len(), count);
            assert!(output.as_slice().iter().all(Option::is_some));
            drop(output);
            assert_eq!(fixture.budget.used_bytes(), baseline);
        }
        let mut samples = Vec::with_capacity(operations);
        let mut retained = 0;
        for _ in 0..operations {
            let started = Instant::now();
            let output = crate::node_manager::resolve_external_references(
                &fixture.context,
                fixture.handle.node_managers(),
                &references,
            )
            .await?;
            let lookup_ns = started.elapsed().as_nanos();
            assert_eq!(output.as_slice().len(), count);
            assert!(output.as_slice().iter().all(Option::is_some));
            std::hint::black_box(output.as_slice());
            retained = retained.max(fixture.budget.used_bytes() - baseline);
            let retiring = Instant::now();
            drop(output);
            let retirement_ns = retiring.elapsed().as_nanos();
            samples.push(lookup_ns + retirement_ns);
            assert_eq!(fixture.budget.used_bytes(), baseline);
        }
        println!("SERVER_METADATA_SAMPLES inputs={count} nanoseconds={samples:?}");
        samples.sort_unstable();
        let percentile = |numerator: usize| {
            let rank = (samples.len() * numerator).div_ceil(100);
            samples[rank.saturating_sub(1)]
        };
        println!(
            "SERVER_METADATA_BENCH inputs={count} operations={operations} p50_ns={} p95_ns={} p99_ns={} retained_bytes={retained} after_drop_used_bytes={} baseline_used_bytes={baseline}",
            percentile(50), percentile(95), percentile(99), fixture.budget.used_bytes(),
        );
    }
    fixture.retire()
}
