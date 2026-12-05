//! Opt-in witness for real TLS handshakes and the final native key owner.

use super::*;
use crate::api;
use ::actix_web::rt;
use ::chrono::Utc;
use actix_web::{App, HttpServer};
use ng_gateway_runtime::execution::ProcessMemory;
use rustls::{
    Error as RustlsError, InconsistentKeys, ProtocolVersion, ServerConnection, StreamOwned,
};
use std::{
    env,
    fs::File,
    io::{self, ErrorKind as StdErrorKind, Read, Result as StdResult, Write},
    net::{Ipv4Addr, TcpListener, TcpStream},
    result::Result as GenericResult,
    thread,
};
use tokio::{task, time};

#[path = "concurrent.rs"]
mod concurrent;
#[path = "rotation.rs"]
mod rotation;

type ProbeResult<T> = GenericResult<T, Box<dyn StdError>>;

/// Record the key selected by the original production resolver during the handshake.
#[derive(Debug)]
struct ObservedResolver {
    inner: Arc<dyn ResolvesServerCert>,
    selected: StdMutex<Option<Arc<CertifiedKey>>>,
}

impl ResolvesServerCert for ObservedResolver {
    fn resolve(&self, hello: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        let key = self.inner.resolve(hello)?;
        *self.selected.lock().ok()? = Some(Arc::clone(&key));
        Some(key)
    }
}

/// Pause this owned process so the external observer can take an allocator snapshot.
fn checkpoint(name: &str, value: usize) -> StdResult<()> {
    {
        let mut output = io::stdout().lock();
        writeln!(output, "NG_WEB_TLS {name} {value}")?;
        output.flush()?;
    }
    io::stdin().read_exact(&mut [0])
}

/// Follow the actual scheduler and installed state with an independent finite deadline.
async fn wait_for(
    label: &'static str,
    mut ready: impl FnMut() -> ProbeResult<bool>,
) -> ProbeResult<()> {
    time::timeout(Duration::from_secs(42), async {
        while !ready()? {
            time::sleep(Duration::from_millis(10)).await;
        }
        Ok::<(), Box<dyn StdError>>(())
    })
    .await
    .map_err(|_| label)?
}

/// Keep serving the real HTTPS listener while the observer completes its requests.
async fn serving_checkpoint(name: &'static str, value: usize) -> ProbeResult<()> {
    task::spawn_blocking(move || checkpoint(name, value)).await??;
    Ok(())
}

/// Accept only a local peer, with a finite deadline for listener and transport IO.
fn accept(listener: &TcpListener) -> StdResult<TcpStream> {
    let timeout = Duration::from_secs(10);
    let deadline = Instant::now() + timeout;
    loop {
        match listener.accept() {
            Ok((socket, _)) => {
                socket.set_nonblocking(false)?;
                socket.set_read_timeout(Some(timeout))?;
                socket.set_write_timeout(Some(timeout))?;
                return Ok(socket);
            }
            Err(error) if error.kind() == StdErrorKind::WouldBlock && Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(1));
            }
            Err(error) => return Err(error),
        }
    }
}

/// Open the explicit synthetic policy supplied by the external peer runner.
fn fixture_policy() -> GenericResult<WebTls, Box<dyn StdError>> {
    let policy: WebTls = serde_json::from_reader(File::open(
        env::var_os("NG_WEB_TLS_FIXTURE").ok_or("TLS fixture policy path")?,
    )?)?;
    policy.validate(5678)?;
    Ok(policy)
}

/// Bound startup and all admitted material operations in this isolated process.
fn fixture_startup() -> StartupContext {
    StartupContext {
        deadline: Instant::now() + Duration::from_secs(60),
        cancellation: Cancellation::from(CancellationToken::new()),
    }
}

/// Refuse a source-valid owned chain when its configured identity reservation is too small.
#[tokio::test]
#[ignore = "requires the generated provided certificate chain and exact startup policy"]
async fn provided_certificate_retained_admission() -> GenericResult<(), Box<dyn StdError>> {
    let WebTls::Provided(policy) = fixture_policy()? else {
        return Err("expected a provided policy".into());
    };
    let identity = policy.work_limits.identity_bytes;
    let owner = TlsOwner::new(
        &WebTls::Provided(policy),
        &fixture_startup(),
        &ProcessMemory::with_limits(512 * 1024 * 1024, 64 * 1024 * 1024)?,
    )?
    .ok_or("TLS owner")?;
    let budget = owner.control.retained.clone();
    let root = ByteBudget::control_bytes()?;
    let result = owner.prepare().await;
    if env::var_os("NG_WEB_TLS_EXPECT_IDENTITY_REFUSAL").is_some() {
        let Err(error) = result else {
            return Err("underfunded certificate chain published".into());
        };
        assert!(matches!(*error, Error::IdentityCapacity));
        assert!(owner.quota_source().sample_tls().is_none());
        let stopped = owner.stop().await;
        assert!(matches!(stopped, Err(failure) if matches!(*failure, Error::IdentityCapacity)));
    } else {
        let config = result?;
        assert_eq!(budget.used_bytes(), root + identity);
        let observation = owner.quota_source().sample_tls().ok_or("TLS ready quota")?;
        assert!(observation.work.accepting);
        assert!(observation.pem.footprint.der_total_bytes.0 > 256 * 1024);
        owner.stop().await?;
        drop(config);
    }
    drop(owner);
    assert_eq!(budget.used_bytes(), root);
    Ok(())
}

/// Exercise the real owner through an authenticated external TLS 1.2 and TLS 1.3 peer.
#[tokio::test]
#[ignore = "requires the controlled TLS peer and allocator observer"]
async fn independent_peer_and_native_retirement() -> GenericResult<(), Box<dyn StdError>> {
    let policy = fixture_policy()?;
    let limits = match &policy {
        WebTls::Provided(p) => p.work_limits,
        WebTls::Managed(p) => p.work_limits,
        WebTls::Disabled => return Err("expected a TLS identity".into()),
    };
    let owner = TlsOwner::new(
        &policy,
        &fixture_startup(),
        &ProcessMemory::with_limits(512 * 1024 * 1024, 64 * 1024 * 1024)?,
    )?
    .ok_or("TLS owner")?;
    let budget = owner.control.retained.clone();
    let root = ByteBudget::control_bytes()?;
    let identity = root + limits.identity_bytes;
    assert_eq!(budget.used_bytes(), root);
    checkpoint("before-prepare", root)?;
    let config = owner.prepare().await?;
    assert_eq!(budget.used_bytes(), identity);
    let quota = owner.quota_source();
    let installed = quota.sample_tls().ok_or("TLS ready quota")?;
    let effective = usize::try_from(installed.work.effective_signer_bytes.0)?;
    assert_eq!(installed.work.signer_bytes.0, limits.signer_bytes as u64);
    assert!(effective >= limits.signer_bytes);
    checkpoint("after-prepare", identity)?;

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
    let tls13_only = env::var_os("NG_WEB_TLS_PROBE_TLS13_ONLY").is_some();
    if env::var_os("NG_WEB_TLS_PROBE_SIGNER_REFUSAL").is_some() {
        assert!(limits.signer_bytes < effective);
        let occupied = budget.limit() - identity - limits.signer_bytes;
        let competing_lease = budget.reserve(occupied).ok_or("competing retained owner")?;
        checkpoint("before-refused-peer", port)?;
        let mut stream = StreamOwned::new(
            ServerConnection::new(Arc::clone(&peer_config))?,
            accept(&listener)?,
        );
        assert!(stream.read_exact(&mut [0u8; 4]).is_err());
        assert_eq!(budget.used_bytes(), identity + occupied);
        let refused = quota
            .sample_tls()
            .ok_or("TLS refusal sample")?
            .work
            .refused_signer;
        assert_eq!(refused.0, 1);
        checkpoint("after-refusal", usize::try_from(refused.0)?)?;
        drop(competing_lease);
        assert_eq!(budget.used_bytes(), identity);
    }
    for (phase, version) in [
        ("before-tls12", ProtocolVersion::TLSv1_2),
        ("before-tls13", ProtocolVersion::TLSv1_3),
    ] {
        if tls13_only && version == ProtocolVersion::TLSv1_2 {
            continue;
        }
        checkpoint(phase, port)?;
        let mut stream = StreamOwned::new(
            ServerConnection::new(Arc::clone(&peer_config))?,
            accept(&listener)?,
        );
        let mut request = [0u8; 4];
        stream.read_exact(&mut request)?;
        assert_eq!(&request, b"ping");
        assert_eq!(stream.conn.protocol_version(), Some(version));
        stream.write_all(b"pong")?;
        stream.conn.send_close_notify();
        stream.flush()?;
        assert_eq!(budget.used_bytes(), identity);
    }
    drop(peer_config);
    let certified = observed
        .selected
        .lock()
        .map_err(|_| "TLS resolver observation poisoned")?
        .take()
        .ok_or("peer did not select a key")?;
    drop(observed);
    checkpoint("before-choose", identity)?;
    let signer = certified
        .key
        .choose_scheme(&[
            SignatureScheme::ECDSA_NISTP256_SHA256,
            SignatureScheme::ECDSA_NISTP384_SHA384,
            SignatureScheme::ECDSA_NISTP521_SHA512,
            SignatureScheme::ED25519,
            SignatureScheme::ML_DSA_44,
            SignatureScheme::ML_DSA_65,
            SignatureScheme::ML_DSA_87,
            SignatureScheme::RSA_PSS_SHA256,
        ])
        .ok_or("admitted native signer")?;
    drop(certified);
    let signing = identity + effective;
    assert_eq!(budget.used_bytes(), signing);
    checkpoint("after-choose", signing)?;

    for (signed, released) in [
        ("after-sign", "after-output"),
        ("after-repeat-sign", "after-repeat-output"),
    ] {
        let output = signer.sign(b"Web TLS synthetic ownership witness")?;
        assert!(!output.is_empty());
        checkpoint(signed, output.len())?;
        drop(output);
        checkpoint(released, budget.used_bytes())?;
    }
    owner.stop().await?;
    drop(owner);
    assert!(signer.sign(b"retired owner").is_err());
    drop(config);
    assert_eq!(budget.used_bytes(), signing);
    checkpoint("last-signer", signing)?;
    drop(signer);
    assert_eq!(budget.used_bytes(), root);
    checkpoint("released", root)?;
    Ok(())
}

/// Serve the existing public health route under the explicit fixture TLS configuration.
#[actix_web::test]
#[ignore = "requires the owned HTTPS listener and independent trust roots"]
async fn explicit_web_tls_identity_serves_public_health() -> ProbeResult<()> {
    let policy = fixture_policy()?;
    let port = policy.port().ok_or("fixture HTTPS port")?;
    let managed = matches!(policy, WebTls::Managed(_));
    let owner = TlsOwner::new(
        &policy,
        &fixture_startup(),
        &ProcessMemory::with_limits(512 * 1024 * 1024, 64 * 1024 * 1024)?,
    )?
    .ok_or("TLS owner")?;
    let retained = owner.control.retained.clone();
    let root = ByteBudget::control_bytes()?;
    assert_eq!(retained.used_bytes(), root);
    checkpoint("before-prepare", root)?;
    let config = owner.prepare().await?;
    if managed {
        let initial = owner
            .control
            .quota
            .installed_expiry()
            .ok_or("initial leaf expiry")?;
        wait_for(
            "scheduled leaf reaches the authority validity limit",
            || {
                Ok(owner
                    .control
                    .quota
                    .installed_expiry()
                    .is_some_and(|expiry| expiry > initial))
            },
        )
        .await?;
    }
    let expiry = owner
        .control
        .quota
        .installed_expiry()
        .ok_or("installed expiry")?;
    let quota = owner.quota_source();
    let available = quota
        .sample_tls()
        .ok_or("public listener TLS observation")?;
    assert!(available.pem.accepting && available.work.accepting);
    let server = HttpServer::new(|| App::new().configure(api::configure_public_routes))
        .disable_signals()
        .workers(1)
        .shutdown_timeout(2)
        .bind_rustls_0_23((Ipv4Addr::LOCALHOST, port), config.as_ref().clone())?
        .run();
    let handle = server.handle();
    let server = rt::spawn(server);
    let observed = async {
        serving_checkpoint("health-ready", usize::from(port)).await?;
        if managed {
            wait_for("managed listener identity expires", || {
                Ok(Utc::now().timestamp() >= expiry)
            })
            .await?;
            let expired = quota
                .sample_tls()
                .ok_or("expired listener TLS observation")?;
            assert!(!expired.pem.accepting && !expired.work.accepting);
            assert_eq!(available.work.owner_id, expired.work.owner_id);
            serving_checkpoint(
                "managed-expired",
                usize::try_from(expired.work.sampled_at.timestamp())?,
            )
            .await?;
        }
        Ok::<(), Box<dyn StdError>>(())
    }
    .await;
    time::timeout(Duration::from_secs(12), async {
        handle.stop(observed.is_ok()).await;
        server.await
    })
    .await???;
    observed?;
    owner.stop().await?;
    drop(owner);
    drop(config);
    assert_eq!(retained.used_bytes(), root);
    checkpoint("released", root)?;
    Ok(())
}

/// Reject a mismatched external pair during the normal TLS startup admission.
#[tokio::test]
#[ignore = "requires a supplied certificate and a different valid private key"]
async fn provided_replacement_key_mismatch_is_refused() -> ProbeResult<()> {
    let policy = fixture_policy()?;
    assert!(matches!(policy, WebTls::Provided(_)));
    let owner = TlsOwner::new(
        &policy,
        &fixture_startup(),
        &ProcessMemory::with_limits(512 * 1024 * 1024, 64 * 1024 * 1024)?,
    )?
    .ok_or("TLS owner")?;
    let retained = owner.control.retained.clone();
    let root = ByteBudget::control_bytes()?;
    let Err(refusal) = owner.prepare().await else {
        return Err("TLS owner admitted a mismatched replacement".into());
    };
    assert!(matches!(
        *refusal,
        Error::Rustls(RustlsError::InconsistentKeys(InconsistentKeys::KeyMismatch))
    ));
    assert!(owner.quota_source().sample_tls().is_none());
    assert!(matches!(
        owner.stop().await,
        Err(error) if Arc::ptr_eq(&error, &refusal)
    ));
    checkpoint("key-mismatch", usize::try_from(Utc::now().timestamp())?)?;
    drop(owner);
    assert_eq!(retained.used_bytes(), root);
    checkpoint("released", root)?;
    Ok(())
}
