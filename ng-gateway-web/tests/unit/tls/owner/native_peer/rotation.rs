//! Bind real managed renewal and independent TLS peers to the original retained domain.

use super::*;
use crate::tls::{owner_tests::RenewalOutcome, Error as TlsError, RenewalWait};
use ::aws_lc_rs::signature::{UnparsedPublicKey, ECDSA_P256_SHA256_ASN1};
use ::chrono::Utc;
use ::rustls::Error as RustlsError;
use ng_gateway_runtime::execution::ProcessMemory;
use oneshot::{Receiver, Sender};
use rustls::ProtocolVersion::{TLSv1_2, TLSv1_3};
use std::{env, io::Result as StdResult, net::Ipv4Addr, sync::Mutex as StdMutex};
use tokio::{
    sync::oneshot,
    time::{self, Instant as TimeInstant},
};
use x509_parser::parse_x509_certificate;

type Peer = StreamOwned<ServerConnection, TcpStream>;

/// Read the next encrypted application message from this same live peer.
fn exchange(peer: &mut Peer) -> ProbeResult<()> {
    let mut received = [0; 4];
    peer.read_exact(&mut received)?;
    assert_eq!(&received, b"ping");
    peer.write_all(b"pong")?;
    peer.flush()?;
    Ok(())
}

/// Finish one verified fixture TLS connection normally.
fn finish(mut peer: Peer) -> StdResult<()> {
    peer.conn.send_close_notify();
    peer.flush()
}

/// Complete an authenticated connection and check its negotiated version.
fn connect(
    listener: &TcpListener,
    config: &Arc<ServerConfig>,
    version: ProtocolVersion,
) -> ProbeResult<Peer> {
    let mut peer = StreamOwned::new(
        ServerConnection::new(Arc::clone(config))?,
        accept(listener)?,
    );
    exchange(&mut peer)?;
    assert_eq!(peer.conn.protocol_version(), Some(version));
    Ok(peer)
}

/// Require the real Rustls resolver to refuse a new handshake before it chooses a key.
fn reject_handshake(listener: &TcpListener, config: &Arc<ServerConfig>) -> ProbeResult<()> {
    let mut connection = ServerConnection::new(Arc::clone(config))?;
    let mut socket = accept(listener)?;
    let Err(error) = connection.complete_io(&mut socket) else {
        return Err("expired certificate admitted a new TLS handshake".into());
    };
    assert!(matches!(
        error.get_ref().and_then(|inner| inner.downcast_ref::<RustlsError>()),
        Some(RustlsError::General(reason)) if reason == "no server certificate chain resolved"
    ));
    Ok(())
}

/// Retain the old admitted native signer across a real scheduled leaf rotation.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires an owned managed store and independent TLS peers"]
async fn managed_renewal_overlaps_the_original_signer_and_recovers_the_committed_leaf(
) -> ProbeResult<()> {
    let policy = fixture_policy()?;
    let WebTls::Managed(managed) = &policy else {
        return Err("expected managed TLS policy".into());
    };
    let identity_bytes = managed.work_limits.identity_bytes;
    let signer_bytes = managed.work_limits.signer_bytes;
    let owner = TlsOwner::new(
        &policy,
        &fixture_startup(),
        &ProcessMemory::with_limits(512 * 1024 * 1024, 64 * 1024 * 1024)?,
    )?
    .ok_or("managed TLS owner")?;
    let used = owner.control.retained.clone();
    let root = ByteBudget::control_bytes()?;
    assert_eq!(used.used_bytes(), root);
    checkpoint("before-prepare", root)?;
    let config = owner.prepare().await?;
    let quota = owner.quota_source();
    let owner_id = quota
        .sample_tls()
        .ok_or("managed TLS witness")?
        .work
        .owner_id;
    let old_expiry = owner
        .control
        .quota
        .installed_expiry()
        .ok_or("old leaf expiry")?;
    let due = old_expiry
        .checked_sub(i64::try_from(managed.renew_before_seconds)?)
        .ok_or("renewal time")?;
    let observed = Arc::new(ObservedResolver {
        inner: Arc::clone(&config.cert_resolver),
        selected: StdMutex::new(None),
    });
    let mut peer_config = config.as_ref().clone();
    peer_config.cert_resolver = Arc::clone(&observed) as Arc<dyn ResolvesServerCert>;
    let peer_config = Arc::new(peer_config);
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    listener.set_nonblocking(true)?;
    let port = usize::from(listener.local_addr()?.port());
    checkpoint("old-ready", port)?;
    let mut old_peer = connect(&listener, &peer_config, TLSv1_3)?;
    let old = observed
        .selected
        .lock()
        .map_err(|_| "selected certificate witness")?
        .take()
        .ok_or("selected old certificate")?;
    let old_certified = Arc::downgrade(&old);
    let (_, parsed) =
        parse_x509_certificate(old.end_entity_cert()?.as_ref()).map_err(|_| "old leaf DER")?;
    let old_public = parsed.public_key().subject_public_key.data.to_vec();
    let old_signer = old
        .key
        .choose_scheme(&[SignatureScheme::ECDSA_NISTP256_SHA256])
        .ok_or("old generation signer")?;
    drop(old);
    let old_charge = root + identity_bytes + signer_bytes;
    wait_for("initial signer ownership", || {
        Ok(used.used_bytes() == old_charge)
    })
    .await?;
    checkpoint("old-signer", old_charge)?;

    // Allow another handshake on the old generation while denying a new identity lease.
    let occupied = used
        .limit()
        .checked_sub(old_charge + signer_bytes)
        .ok_or("competing owner size")?;
    let competitor = used.reserve(occupied).ok_or("competing retained owner")?;
    wait_for("renewal becomes due", || Ok(Utc::now().timestamp() >= due)).await?;
    let refusals = || -> ProbeResult<u64> {
        quota
            .sample_tls()
            .map(|sample| sample.work.refused_identity.0)
            .ok_or("renewal refusal witness".into())
    };
    let before = refusals()?;
    wait_for("fresh due renewal refusal", || Ok(refusals()? > before)).await?;
    assert_eq!(owner.control.quota.installed_expiry(), Some(old_expiry));
    checkpoint("renewal-refused", usize::try_from(refusals()? - before)?)?;
    checkpoint("pressure-peer", port)?;
    finish(connect(&listener, &peer_config, TLSv1_3)?)?;
    drop(
        observed
            .selected
            .lock()
            .map_err(|_| "pressure certificate witness")?
            .take(),
    );
    assert_eq!(used.used_bytes(), old_charge + occupied);
    checkpoint("pressure-verified", used.used_bytes())?;
    drop(competitor);

    wait_for("live resolver generation changes", || {
        Ok(owner
            .control
            .quota
            .installed_expiry()
            .is_some_and(|expiry| expiry > old_expiry))
    })
    .await?;
    let new_expiry = owner
        .control
        .quota
        .installed_expiry()
        .ok_or("new leaf expiry")?;
    assert!(old_certified.upgrade().is_none());
    let both = old_charge + identity_bytes;
    assert_eq!(used.used_bytes(), both);
    assert_eq!(
        quota
            .sample_tls()
            .ok_or("rotated TLS witness")?
            .work
            .owner_id,
        owner_id
    );
    checkpoint("rotation-installed", both)?;
    checkpoint("new-peer", port)?;
    finish(connect(&listener, &peer_config, TLSv1_3)?)?;
    assert_eq!(used.used_bytes(), both);
    checkpoint("held-old-peer", both)?;
    exchange(&mut old_peer)?;
    assert!(Utc::now().timestamp() < old_expiry);
    let message = b"Web TLS retained generation fixture";
    let signature = old_signer.sign(message)?;
    UnparsedPublicKey::new(&ECDSA_P256_SHA256_ASN1, &old_public)
        .verify(message, &signature)
        .map_err(|_| "old generation signature verification")?;
    checkpoint("old-signature", signature.len())?;
    drop(signature);
    drop(old_signer);
    let active = root + identity_bytes;
    wait_for("retired generation credit returned", || {
        Ok(used.used_bytes() == active)
    })
    .await?;
    checkpoint("old-signer-retired", active)?;
    exchange(&mut old_peer)?;
    finish(old_peer)?;

    owner.stop().await?;
    drop(owner);
    drop(peer_config);
    drop(observed);
    drop(config);
    assert_eq!(used.used_bytes(), root);
    checkpoint("owner-retired", root)?;

    let reopened = TlsOwner::new(
        &policy,
        &fixture_startup(),
        &ProcessMemory::with_limits(512 * 1024 * 1024, 64 * 1024 * 1024)?,
    )?
    .ok_or("reopened managed owner")?;
    let reopened_config = reopened.prepare().await?;
    assert_eq!(reopened.control.quota.installed_expiry(), Some(new_expiry));
    assert_ne!(
        reopened
            .quota_source()
            .sample_tls()
            .ok_or("reopened TLS witness")?
            .work
            .owner_id,
        owner_id
    );
    checkpoint("reopened", port)?;
    finish(connect(&listener, &reopened_config, TLSv1_3)?)?;
    let reopened_credit = reopened.control.retained.clone();
    reopened.stop().await?;
    drop(reopened);
    drop(reopened_config);
    assert_eq!(reopened_credit.used_bytes(), root);
    checkpoint("released", root)?;
    Ok(())
}

/// Keep a leaf installed until its real expiry, then let the same owner recover.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires a short-lived managed policy and independent TLS peers"]
async fn managed_leaf_expiry_refuses_new_handshakes_until_same_owner_recovers() -> ProbeResult<()> {
    let policy = fixture_policy()?;
    let WebTls::Managed(managed) = &policy else {
        return Err("expected managed TLS policy".into());
    };
    let owner = TlsOwner::new(
        &policy,
        &fixture_startup(),
        &ProcessMemory::with_limits(512 * 1024 * 1024, 64 * 1024 * 1024)?,
    )?
    .ok_or("managed TLS owner")?;
    let retained = owner.control.retained.clone();
    let root = ByteBudget::control_bytes()?;
    let active = root + managed.work_limits.identity_bytes;
    assert_eq!(retained.used_bytes(), root);
    checkpoint("before-prepare", root)?;
    let config = owner.prepare().await?;
    let quota = owner.quota_source();
    let sample =
        || -> ProbeResult<_> { quota.sample_tls().ok_or("managed TLS quota witness".into()) };
    let initial = sample()?;
    assert!(initial.pem.accepting && initial.work.accepting);
    let old_expiry = owner
        .control
        .quota
        .installed_expiry()
        .ok_or("old leaf expiry")?;
    let due = old_expiry
        .checked_sub(i64::try_from(managed.renew_before_seconds)?)
        .ok_or("renewal time")?;
    let observed = Arc::new(ObservedResolver {
        inner: Arc::clone(&config.cert_resolver),
        selected: StdMutex::new(None),
    });
    let mut peer_config = config.as_ref().clone();
    peer_config.cert_resolver = Arc::clone(&observed) as Arc<dyn ResolvesServerCert>;
    let peer_config = Arc::new(peer_config);
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    listener.set_nonblocking(true)?;
    let port = usize::from(listener.local_addr()?.port());

    // Leave signing capacity free while an independent retained lease prevents renewal.
    let occupied = retained
        .limit()
        .checked_sub(active + managed.work_limits.signer_bytes)
        .ok_or("competing owner size")?;
    let competitor = retained
        .reserve(occupied)
        .ok_or("competing retained owner")?;
    checkpoint("initial-peer", port)?;
    let mut old_peer = connect(&listener, &peer_config, TLSv1_3)?;
    assert!(observed
        .selected
        .lock()
        .map_err(|_| "selected certificate witness")?
        .take()
        .is_some());
    assert_eq!(retained.used_bytes(), active + occupied);

    wait_for("renewal becomes due", || Ok(Utc::now().timestamp() >= due)).await?;
    let before = sample()?.work.refused_identity.0;
    wait_for("renewal refused inside the validity window", || {
        let current = sample()?;
        assert!(current.pem.accepting && current.work.accepting);
        Ok(current.work.refused_identity.0 > before)
    })
    .await?;
    assert_eq!(owner.control.quota.installed_expiry(), Some(old_expiry));
    checkpoint(
        "renewal-refused",
        usize::try_from(sample()?.work.refused_identity.0 - before)?,
    )?;

    wait_for("installed leaf expires", || {
        Ok(Utc::now().timestamp() >= old_expiry)
    })
    .await?;
    let expired = sample()?;
    assert!(!expired.pem.accepting && !expired.work.accepting);
    assert_eq!(expired.work.owner_id, initial.work.owner_id);
    assert_eq!(owner.control.quota.installed_expiry(), Some(old_expiry));
    checkpoint(
        "expired-at",
        usize::try_from(expired.work.sampled_at.timestamp())?,
    )?;
    checkpoint("expired-peer", port)?;
    reject_handshake(&listener, &peer_config)?;
    assert!(observed
        .selected
        .lock()
        .map_err(|_| "expired certificate witness")?
        .is_none());
    assert_eq!(
        sample()?.work.refused_signer.0,
        expired.work.refused_signer.0
    );
    assert_eq!(retained.used_bytes(), active + occupied);
    checkpoint("expired-rejected", usize::try_from(Utc::now().timestamp())?)?;

    // The already established connection can still exchange application data.
    checkpoint("existing-peer", usize::try_from(Utc::now().timestamp())?)?;
    exchange(&mut old_peer)?;
    finish(old_peer)?;
    drop(competitor);

    wait_for(
        "new leaf installed after the retained lease is released",
        || {
            Ok(owner
                .control
                .quota
                .installed_expiry()
                .is_some_and(|expiry| expiry > old_expiry))
        },
    )
    .await?;
    let recovered = sample()?;
    assert!(recovered.pem.accepting && recovered.work.accepting);
    assert_eq!(recovered.work.owner_id, initial.work.owner_id);
    assert_eq!(retained.used_bytes(), active);
    checkpoint("recovered-peer", port)?;
    finish(connect(&listener, &peer_config, TLSv1_3)?)?;
    assert_eq!(retained.used_bytes(), active);
    checkpoint("settled", active)?;
    owner.stop().await?;
    drop(owner);
    drop(peer_config);
    drop(observed);
    drop(config);
    assert_eq!(retained.used_bytes(), root);
    checkpoint("released", root)?;
    Ok(())
}

/// Observe the real scheduler at the two-identity retained boundary without a competing signer.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires the owned managed store and independent TLS peers"]
async fn managed_renewal_at_exact_retained_boundary() -> ProbeResult<()> {
    let policy = fixture_policy()?;
    let WebTls::Managed(managed) = &policy else {
        return Err("expected managed TLS policy".into());
    };
    let identity = managed.work_limits.identity_bytes;
    let two_identities = identity.checked_mul(2).ok_or("two identity leases")?;
    let owner = TlsOwner::new(
        &policy,
        &fixture_startup(),
        &ProcessMemory::with_limits(512 * 1024 * 1024, 64 * 1024 * 1024)?,
    )?
    .ok_or("managed TLS owner")?;
    let budget = owner.control.retained.clone();
    let root = ByteBudget::control_bytes()?;
    let complete = two_identities
        .checked_add(root)
        .ok_or("complete rotation floor")?;
    let limit = budget.limit();
    assert!(limit == two_identities || limit == complete);
    assert_eq!(budget.used_bytes(), root);
    checkpoint("before-prepare", root)?;
    let config = owner.prepare().await?;
    let quota = owner.quota_source();
    let expiry = owner
        .control
        .quota
        .installed_expiry()
        .ok_or("first leaf expiry")?;
    let renewal = expiry
        .checked_sub(i64::try_from(managed.renew_before_seconds)?)
        .ok_or("renewal due")?;
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    listener.set_nonblocking(true)?;
    let port = usize::from(listener.local_addr()?.port());
    checkpoint("old-peer", port)?;
    finish(connect(&listener, &config, TLSv1_3)?)?;
    wait_for("no signer at the retained boundary", || {
        Ok(budget.used_bytes() == root + identity)
    })
    .await?;
    checkpoint("first-retained", root + identity)?;

    if limit < complete {
        wait_for("legacy renewal becomes due", || {
            Ok(Utc::now().timestamp() >= renewal)
        })
        .await?;
        let refused = || -> ProbeResult<u64> {
            Ok(quota
                .sample_tls()
                .ok_or("TLS sample")?
                .work
                .refused_identity
                .0)
        };
        let prior = refused()?;
        wait_for(
            "legacy generation refused after its renewal due time",
            || Ok(refused()? > prior),
        )
        .await?;
        assert_eq!(budget.limit() - budget.used_bytes(), identity - root);
        assert_eq!(owner.control.quota.installed_expiry(), Some(expiry));
        checkpoint("renewal-refused", usize::try_from(refused()? - prior)?)?;
    } else {
        wait_for("rotation at the complete retained boundary", || {
            Ok(owner
                .control
                .quota
                .installed_expiry()
                .is_some_and(|now| now > expiry))
        })
        .await?;
        let tracked = quota
            .sample_tls()
            .ok_or("renewed TLS sample")?
            .work
            .retained_backing
            .peak
            .0;
        assert_eq!(usize::try_from(tracked)?, complete);
        checkpoint("rotation-installed", complete)?;
    }

    checkpoint("second-peer", port)?;
    finish(connect(&listener, &config, TLSv1_3)?)?;
    owner.stop().await?;
    drop(owner);
    drop(config);
    assert_eq!(budget.used_bytes(), root);
    checkpoint("released", root)?;
    Ok(())
}

struct PausedRenewal {
    reached: Receiver<(Instant, RenewalOutcome)>,
    resume: Sender<()>,
}

fn pause_renewal(owner: &TlsOwner, candidate_only: bool) -> ProbeResult<PausedRenewal> {
    let (signal, reached) = oneshot::channel();
    let (resume, waiting) = oneshot::channel();
    let signal = StdMutex::new(Some((signal, waiting)));
    let mut checkpoint = owner
        .control
        .after_renewal
        .lock()
        .map_err(|_| "TLS renewal checkpoint")?;
    assert!(checkpoint.is_none());
    *checkpoint = Some(Arc::new(move |deadline, result| {
        let outcome = RenewalOutcome::from(result);
        if candidate_only && outcome != RenewalOutcome::Candidate {
            return Ok(None);
        }
        let (notice, waiter) = signal
            .lock()
            .map_err(|_| TlsError::Invalid("TLS renewal observation"))?
            .take()
            .ok_or(TlsError::Invalid("TLS renewal checkpoint ran twice"))?;
        let wait: RenewalWait = Box::pin(async move {
            let _ = notice.send((deadline, outcome));
            let _ = time::timeout(Duration::from_secs(8), waiter).await;
        });
        Ok(Some(wait))
    }));
    Ok(PausedRenewal { reached, resume })
}

/// Observe scheduled and transport refusals after the committed authority expires.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires a short-lived authority and independent TLS peers"]
async fn managed_authority_expiry_stops_scheduled_signing() -> ProbeResult<()> {
    let policy = fixture_policy()?;
    let WebTls::Managed(managed) = &policy else {
        return Err("expected managed TLS policy".into());
    };
    let owner = TlsOwner::new(
        &policy,
        &fixture_startup(),
        &ProcessMemory::with_limits(512 * 1024 * 1024, 64 * 1024 * 1024)?,
    )?
    .ok_or("managed TLS owner")?;
    let retained = owner.control.retained.clone();
    let root = ByteBudget::control_bytes()?;
    let active = root + managed.work_limits.identity_bytes;
    assert_eq!(retained.used_bytes(), root);
    checkpoint("before-prepare", root)?;
    let config = owner.prepare().await?;
    let initial_expiry = owner
        .control
        .quota
        .installed_expiry()
        .ok_or("initial leaf expiry")?;
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    listener.set_nonblocking(true)?;
    let port = usize::from(listener.local_addr()?.port());
    for (version, phase) in [(TLSv1_2, "initial-tls12"), (TLSv1_3, "initial-tls13")] {
        checkpoint(phase, port)?;
        finish(connect(&listener, &config, version)?)?;
    }

    wait_for("first scheduled rotation", || {
        Ok(owner
            .control
            .quota
            .installed_expiry()
            .is_some_and(|expiry| expiry > initial_expiry))
    })
    .await?;
    let capped_expiry = owner
        .control
        .quota
        .installed_expiry()
        .ok_or("authority-capped leaf expiry")?;
    let quota = owner.quota_source();
    let before = quota.sample_tls().ok_or("valid TLS quota witness")?;
    assert!(before.pem.accepting && before.work.accepting);
    for (version, phase) in [(TLSv1_2, "capped-tls12"), (TLSv1_3, "capped-tls13")] {
        checkpoint(phase, port)?;
        finish(connect(&listener, &config, version)?)?;
    }

    wait_for("installed chain reaches expiry", || {
        Ok(Utc::now().timestamp() >= capped_expiry)
    })
    .await?;
    let expired = quota.sample_tls().ok_or("expired TLS quota witness")?;
    assert!(!expired.pem.accepting && !expired.work.accepting);
    checkpoint(
        "authority-expired",
        usize::try_from(expired.work.sampled_at.timestamp())?,
    )?;
    for phase in ["expired-tls12", "expired-tls13"] {
        checkpoint(phase, port)?;
        reject_handshake(&listener, &config)?;
    }

    // Let any worker started in the last valid second retire before observing failures.
    wait_for("expiry has passed", || {
        Ok(Utc::now().timestamp() > capped_expiry)
    })
    .await?;
    for phase in ["renewal-denied-first", "renewal-denied-next"] {
        let observer = pause_renewal(&owner, false)?;
        let (deadline, outcome) =
            time::timeout(Duration::from_secs(10), observer.reached).await??;
        assert_eq!(outcome, RenewalOutcome::Invalid("authority time admission"));
        assert!(Instant::now() < deadline);
        observer
            .resume
            .send(())
            .map_err(|_| "expired renewal worker ended before release")?;
        checkpoint(phase, usize::try_from(Utc::now().timestamp())?)?;
    }
    let after = quota.sample_tls().ok_or("post-renewal TLS quota witness")?;
    assert!(!after.pem.accepting && !after.work.accepting);
    assert_eq!(after.work.owner_id, before.work.owner_id);
    assert_eq!(owner.control.quota.installed_expiry(), Some(capped_expiry));
    assert_eq!(after.work.refused_work, before.work.refused_work);
    assert_eq!(after.work.refused_identity, before.work.refused_identity);
    wait_for(
        "failed renewal releases its unused identity reservation",
        || Ok(retained.used_bytes() == active),
    )
    .await?;
    checkpoint("retained", active)?;
    owner.stop().await?;
    drop(owner);
    drop(config);
    assert_eq!(retained.used_bytes(), root);
    checkpoint("runtime-released", root)?;
    Ok(())
}

/// Reopen the same expired authority in a fresh fixture process.
#[tokio::test]
#[ignore = "requires the store left by the managed authority expiry probe"]
async fn managed_authority_expiry_refuses_fresh_owner() -> ProbeResult<()> {
    let policy = fixture_policy()?;
    let owner = TlsOwner::new(
        &policy,
        &fixture_startup(),
        &ProcessMemory::with_limits(512 * 1024 * 1024, 64 * 1024 * 1024)?,
    )?
    .ok_or("managed TLS owner")?;
    let retained = owner.control.retained.clone();
    let root = ByteBudget::control_bytes()?;
    let Err(refusal) = owner.prepare().await else {
        return Err("expired authority admitted a fresh TLS owner".into());
    };
    assert!(matches!(
        *refusal,
        Error::Invalid("authority time admission")
    ));
    assert!(owner.quota_source().sample_tls().is_none());
    assert!(matches!(
        owner.stop().await,
        Err(error) if Arc::ptr_eq(&error, &refusal)
    ));
    checkpoint("reopen-rejected", usize::try_from(Utc::now().timestamp())?)?;
    drop(owner);
    assert_eq!(retained.used_bytes(), root);
    checkpoint("reopen-released", root)?;
    Ok(())
}

/// Cross the actual publish deadline after a durable renewal and then observe the next live cycle.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires an owned managed store and independent TLS peers"]
async fn managed_leaf_committed_late_is_selected_on_the_following_cycle() -> ProbeResult<()> {
    let policy = fixture_policy()?;
    let WebTls::Managed(managed) = &policy else {
        return Err("expected managed TLS policy".into());
    };
    let expect_recovery = env::var_os("NG_WEB_TLS_EXPECT_LATE_RECOVERY").is_some();
    let owner = TlsOwner::new(
        &policy,
        &fixture_startup(),
        &ProcessMemory::with_limits(512 * 1024 * 1024, 64 * 1024 * 1024)?,
    )?
    .ok_or("managed TLS owner")?;
    let retained = owner.control.retained.clone();
    let root = ByteBudget::control_bytes()?;
    let identity = managed.work_limits.identity_bytes;
    checkpoint("before-prepare", root)?;
    let config = owner.prepare().await?;
    let initial = owner
        .control
        .quota
        .installed_expiry()
        .ok_or("initial active expiry")?;
    let first = pause_renewal(&owner, true)?;
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    listener.set_nonblocking(true)?;
    let port = usize::from(listener.local_addr()?.port());
    checkpoint("initial-peer", port)?;
    finish(connect(&listener, &config, TLSv1_3)?)?;

    let (deadline, first_result) = time::timeout(Duration::from_secs(40), first.reached).await??;
    assert_eq!(first_result, RenewalOutcome::Candidate);
    assert_eq!(owner.control.quota.installed_expiry(), Some(initial));
    let both = root + 2 * identity;
    assert_eq!(retained.used_bytes(), both);
    checkpoint("committed", both)?;
    checkpoint("pre-deadline-peer", port)?;
    finish(connect(&listener, &config, TLSv1_3)?)?;

    let next = pause_renewal(&owner, false)?;
    time::sleep_until(TimeInstant::from_std(deadline) + Duration::from_millis(10)).await;
    assert!(Instant::now() >= deadline);
    checkpoint("publish-deadline-crossed", 1)?;
    first
        .resume
        .send(())
        .map_err(|_| "first renewal ended before release")?;
    let (_, following) = time::timeout(Duration::from_secs(16), next.reached).await??;
    let expected = if expect_recovery {
        RenewalOutcome::Candidate
    } else {
        RenewalOutcome::Unchanged
    };
    assert_eq!(following, expected);
    assert_eq!(owner.control.quota.installed_expiry(), Some(initial));
    checkpoint("following-result", usize::from(expect_recovery))?;
    next.resume
        .send(())
        .map_err(|_| "next renewal ended before release")?;

    if expect_recovery {
        wait_for("adopt already committed leaf", || {
            Ok(owner
                .control
                .quota
                .installed_expiry()
                .is_some_and(|expiry| expiry > initial))
        })
        .await?;
    }
    wait_for("retire the old or unused generation credit", || {
        Ok(retained.used_bytes() == root + identity)
    })
    .await?;
    if !expect_recovery {
        assert_eq!(owner.control.quota.installed_expiry(), Some(initial));
    }
    checkpoint("verified-retained", root + identity)?;
    checkpoint("following-peer", port)?;
    finish(connect(&listener, &config, TLSv1_3)?)?;
    owner.stop().await?;
    drop(owner);
    drop(config);
    assert_eq!(retained.used_bytes(), root);
    checkpoint("released", root)?;
    Ok(())
}
