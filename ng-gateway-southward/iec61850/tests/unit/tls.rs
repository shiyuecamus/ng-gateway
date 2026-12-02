//! Exact material parsing and real TLS mutual authentication under local PKI fixtures.

use super::*;
use crate::{
    association::Link,
    config::{Association, Limits, MmsConfig, TlsFile, TlsLimits, Transport},
    stream::Stream,
};
use ng_gateway_sdk::{
    southward::transport::{noop::NoopSouthwardTransportMeter, stream::MeteredStream},
    supervision::converter::SouthwardModelConverter,
};
use rcgen::{
    BasicConstraints, Certificate, CertificateParams, CertificateRevocationListParams,
    CertifiedIssuer, DnType, ExtendedKeyUsagePurpose, IsCa, KeyIdMethod, KeyPair, KeyUsagePurpose,
    RevokedCertParams,
};
#[cfg(unix)]
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::{
    error::Error,
    fs,
    io::{self, Read, Write},
    path::PathBuf,
    process::{Command, Stdio},
};
use time::{Duration as TimeDuration, OffsetDateTime};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
};
use tokio_rustls::{TlsAcceptor, TlsConnector};

type Result<T> = std::result::Result<T, Box<dyn Error>>;

#[test]
#[ignore = "paired with the isolated Core native material verification"]
fn retain_signed_fixture_through_native_material_verification() -> Result<()> {
    let runtime = PathBuf::from(
        std::env::var_os("NG_PHASE01_MMS_FIXTURE_ROOT").ok_or("missing fixture root")?,
    );
    let fixture = Fixture::new(false, false)?;
    let staging = runtime.join("policy.tmp");
    let ready = runtime.join("policy.json");
    fs::write(&staging, serde_json::to_vec(&fixture.policy)?)?;
    fs::rename(&staging, &ready)?;
    let deadline = Instant::now() + Duration::from_secs(60);
    while !runtime.join("retire").is_file() {
        if Instant::now() >= deadline {
            return Err("native material fixture was never retired".into());
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    drop(fixture);
    println!("OBSERVED_NATIVE_MMS_SIGNED_FIXTURE_RETIRED");
    Ok(())
}

/// Real local CA, independent client/server keys, signed leafs and a complete signed CRL.
struct Fixture {
    directory: tempfile::TempDir,
    policy: TlsConfig,
    root: CertificateDer<'static>,
    crl: CertificateRevocationListDer<'static>,
    server: CertificateDer<'static>,
    server_key: PrivateKeyDer<'static>,
}

impl Fixture {
    /// Revoke the server or expire the client without changing any wire/config identity.
    fn new(revoked_server: bool, expired_client: bool) -> Result<Self> {
        Self::with_lifetime(revoked_server, expired_client, TimeDuration::days(1))
    }

    /// Real certificate wall-time boundaries can expire during an authenticated connection.
    fn with_lifetime(
        revoked_server: bool,
        expired_client: bool,
        lifetime: TimeDuration,
    ) -> Result<Self> {
        Self::with_revoked_serial(expired_client, lifetime, revoked_server.then_some(2))
    }

    fn with_revoked_serial(
        expired_client: bool,
        lifetime: TimeDuration,
        revoked: Option<u64>,
    ) -> Result<Self> {
        let directory = tempfile::tempdir()?;
        #[cfg(unix)]
        fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o700))?;
        let now = OffsetDateTime::now_utc();
        let mut root = CertificateParams::new(Vec::<String>::new())?;
        root.distinguished_name
            .push(DnType::CommonName, "IEC 61850 loopback test CA");
        root.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        root.key_usages = vec![
            KeyUsagePurpose::DigitalSignature,
            KeyUsagePurpose::KeyCertSign,
            KeyUsagePurpose::CrlSign,
        ];
        root.not_before = now - TimeDuration::days(1);
        root.not_after = now + TimeDuration::days(2);
        let issuer = CertifiedIssuer::self_signed(root, KeyPair::generate()?)?;
        let leaf =
            |name: &str, usage, serial: u64, expired: bool| -> Result<(Certificate, KeyPair)> {
                let mut parameters = CertificateParams::new(vec![name.into()])?;
                parameters.distinguished_name.push(DnType::CommonName, name);
                parameters.extended_key_usages = vec![usage];
                parameters.key_usages = vec![KeyUsagePurpose::DigitalSignature];
                parameters.serial_number = Some(serial.into());
                parameters.not_before = now - TimeDuration::days(1);
                parameters.not_after = if expired {
                    now - TimeDuration::hours(1)
                } else {
                    now + lifetime
                };
                let key = KeyPair::generate()?;
                Ok((parameters.signed_by(&key, &issuer)?, key))
            };
        let (client, client_key) = leaf(
            "mms-client.test",
            ExtendedKeyUsagePurpose::ClientAuth,
            1,
            expired_client,
        )?;
        let (server, server_key) = leaf(
            "ied.example.test",
            ExtendedKeyUsagePurpose::ServerAuth,
            2,
            false,
        )?;
        let crl = CertificateRevocationListParams {
            this_update: now - TimeDuration::hours(1),
            next_update: now + TimeDuration::days(1),
            crl_number: 1u64.into(),
            issuing_distribution_point: None,
            revoked_certs: if let Some(serial) = revoked {
                vec![RevokedCertParams {
                    serial_number: serial.into(),
                    revocation_time: now - TimeDuration::minutes(1),
                    reason_code: None,
                    invalidity_date: None,
                }]
            } else {
                Vec::new()
            },
            key_identifier_method: KeyIdMethod::Sha256,
        }
        .signed_by(&issuer)?;
        let store = |name: &str, bytes: &[u8], private: bool| -> Result<TlsFile> {
            let path = directory.path().join(name);
            fs::write(&path, bytes)?;
            #[cfg(unix)]
            if private {
                fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
            }
            #[cfg(not(unix))]
            let _ = private;
            Ok(TlsFile {
                path,
                sha256: hex::encode(Sha256::digest(bytes)),
            })
        };
        let policy = TlsConfig {
            server_name: "ied.example.test".into(),
            client_certificate: store("client.pem", client.pem().as_bytes(), false)?,
            private_key: store(
                "client-key.pem",
                client_key.serialize_pem().as_bytes(),
                true,
            )?,
            trust_anchors: vec![store("root.pem", issuer.pem().as_bytes(), false)?],
            revocation_lists: vec![store("root.crl", crl.pem()?.as_bytes(), false)?],
            revocation_issuers: vec![store("issuer.pem", issuer.pem().as_bytes(), false)?],
            versions: vec![TlsVersion::Tls13, TlsVersion::Tls12],
            material_check_interval_ms: 100,
            material_timeout_ms: 1000,
            limits: TlsLimits::default(),
        };
        Ok(Self {
            directory,
            policy,
            root: issuer.der().clone(),
            crl: crl.der().clone(),
            server: server.der().clone(),
            server_key: PrivateKeyDer::Pkcs8(server_key.serialize_der().into()),
        })
    }

    /// Server-only mode is intentionally a negative mutual-authentication case.
    fn server_config(&self, mutual: bool) -> Result<rustls::ServerConfig> {
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let builder = rustls::ServerConfig::builder_with_provider(Arc::clone(&provider))
            .with_protocol_versions(&[&rustls::version::TLS13, &rustls::version::TLS12])?;
        let builder = if mutual {
            let mut roots = RootCertStore::empty();
            roots.add(self.root.clone())?;
            let verifier = rustls::server::WebPkiClientVerifier::builder_with_provider(
                Arc::new(roots),
                provider,
            )
            .with_crls([self.crl.clone()])
            .enforce_revocation_expiration()
            .build()?;
            builder.with_client_cert_verifier(verifier)
        } else {
            builder.with_no_client_auth()
        };
        Ok(builder.with_single_cert(vec![self.server.clone()], self.server_key.clone_key())?)
    }
}

/// Exercise genuine encrypted IO; both tasks terminate and the peer validates the client leaf.
async fn roundtrip(fixture: &Fixture, prepared: &Arc<Prepared>, mutual: bool) -> Result<bool> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let acceptor = TlsAcceptor::from(Arc::new(fixture.server_config(mutual)?));
    let peer = tokio::spawn(async move {
        let (socket, _) = listener.accept().await?;
        let mut stream = acceptor.accept(socket).await?;
        let mut bytes = [0; 4];
        stream.read_exact(&mut bytes).await?;
        stream.write_all(&bytes).await?;
        stream.shutdown().await?;
        Ok::<_, std::io::Error>(())
    });
    let result: Result<bool> = async {
        let (configuration, evidence) = prepared.attempt();
        let io = TcpStream::connect(address).await?;
        let mut stream = TlsConnector::from(configuration)
            .connect(
                prepared.server_name.clone(),
                MeteredStream::new(io, Arc::new(NoopSouthwardTransportMeter)),
            )
            .await?;
        let selected = evidence.require_selected().is_ok();
        stream.write_all(b"MMS!").await?;
        let mut bytes = [0; 4];
        stream.read_exact(&mut bytes).await?;
        assert_eq!(&bytes, b"MMS!");
        drop(stream);
        Ok(selected)
    }
    .await;
    // Handshake rejections still close their socket and join the actual peer task.
    let peer_result = peer.await?;
    match result {
        Ok(selected) => {
            peer_result?;
            Ok(selected)
        }
        Err(error) => Err(error),
    }
}

/// Planned close reaches the peer as a TLS EOF. Incomplete writes and expired budgets abort.
#[tokio::test]
async fn planned_tls_close_preserves_unfinished_writes_and_the_deadline() -> Result<()> {
    let fixture = Fixture::new(false, false)?;
    let authority: Arc<dyn ng_gateway_sdk::revocation::Authority> =
        Arc::new(TestAuthority::default());
    let prepared = Prepared::load(
        &fixture.policy,
        Arc::clone(&authority),
        Instant::now() + Duration::from_secs(5),
    )
    .await?;
    let acceptor = TlsAcceptor::from(Arc::new(fixture.server_config(true)?));
    for (case, unfinished, poisoned, expired) in [
        ("idle", false, false, false),
        ("unfinished frame", true, false, false),
        ("invalidated association", false, true, false),
        ("elapsed deadline", false, false, true),
    ] {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        let (config, authentication) = prepared.attempt();
        let socket = TcpStream::connect(address).await?;
        let connector = TlsConnector::from(config);
        let (mut io, mut peer) = tokio::time::timeout(Duration::from_secs(3), async {
            tokio::try_join!(
                connector.connect(
                    prepared.server_name.clone(),
                    MeteredStream::new(socket, Arc::new(NoopSouthwardTransportMeter)),
                ),
                async { acceptor.accept(listener.accept().await?.0).await },
            )
        })
        .await??;
        authentication.require_selected()?;
        let security = prepared.peer(
            io.get_ref()
                .1
                .peer_certificates()
                .ok_or("peer certificate is absent")?,
            &authority,
        )?;
        if unfinished {
            io.get_mut().1.writer().write_all(b"pending")?;
            assert!(io.get_ref().1.wants_write());
        }
        let mut link = Link::new(
            Stream::Tls {
                io: Box::new(io),
                security,
            },
            &MmsConfig {
                transport: Transport::Tls {
                    host: address.ip().to_string(),
                    port: address.port(),
                    security: Box::new(fixture.policy.clone()),
                },
                association: Association::default(),
                report_sources: Vec::new(),
                limits: Limits::default(),
            },
            1,
            1000,
        )?;
        let writer = link.activate()?;
        if poisoned {
            link.invalidate();
        }
        let deadline = if expired {
            Instant::now()
        } else {
            Instant::now() + Duration::from_secs(1)
        };
        let result = link.close_tls(writer, unfinished, deadline).await;
        if expired {
            assert!(matches!(result, Err(error) if error.kind() == io::ErrorKind::TimedOut));
        } else {
            result?;
        }
        let mut bytes = [0; 8];
        let result = tokio::time::timeout(Duration::from_secs(3), peer.read(&mut bytes)).await?;
        if unfinished || poisoned || expired {
            assert!(
                matches!(&result, Err(error) if matches!(
                    error.kind(),
                    io::ErrorKind::UnexpectedEof | io::ErrorKind::ConnectionReset
                )),
                "{case} must not send application data or a graceful close: {result:?}"
            );
        } else {
            assert_eq!(result?, 0, "{case} must deliver a TLS close alert");
        }
    }
    Ok(())
}

#[tokio::test]
async fn revoked_server_wrong_name_and_wrong_trust_reject_real_tls_handshakes() -> Result<()> {
    let revoked = Fixture::new(true, false)?;
    let prepared = Prepared::load(
        &revoked.policy,
        Arc::new(TestAuthority::default()),
        Instant::now() + Duration::from_secs(5),
    )
    .await?;
    assert!(roundtrip(&revoked, &prepared, true).await.is_err());
    let mut wrong_name = Fixture::new(false, false)?;
    wrong_name.policy.server_name = "other.example.test".into();
    let prepared = Prepared::load(
        &wrong_name.policy,
        Arc::new(TestAuthority::default()),
        Instant::now() + Duration::from_secs(5),
    )
    .await?;
    assert!(roundtrip(&wrong_name, &prepared, true).await.is_err());
    let mut wrong_trust = Fixture::new(false, false)?;
    let unrelated = Fixture::new(false, false)?;
    wrong_trust.policy.trust_anchors = unrelated.policy.trust_anchors.clone();
    wrong_trust.policy.revocation_lists = unrelated.policy.revocation_lists.clone();
    wrong_trust.policy.revocation_issuers = unrelated.policy.revocation_issuers.clone();
    let prepared = Prepared::load(
        &wrong_trust.policy,
        Arc::new(TestAuthority::default()),
        Instant::now() + Duration::from_secs(5),
    )
    .await?;
    assert!(roundtrip(&wrong_trust, &prepared, true).await.is_err());
    Ok(())
}

#[tokio::test]
async fn key_mismatch_and_mixed_pem_roles_cannot_create_a_client_identity() -> Result<()> {
    let mut fixture = Fixture::new(false, false)?;
    let unrelated = Fixture::new(false, false)?;
    fixture.policy.private_key = unrelated.policy.private_key.clone();
    assert!(Prepared::load(
        &fixture.policy,
        Arc::new(TestAuthority::default()),
        Instant::now() + Duration::from_secs(5)
    )
    .await
    .is_err());
    fixture.policy.private_key = fixture.policy.client_certificate.clone();
    assert!(Prepared::load(
        &fixture.policy,
        Arc::new(TestAuthority::default()),
        Instant::now() + Duration::from_secs(5)
    )
    .await
    .is_err());
    Ok(())
}

#[tokio::test]
async fn complete_material_authenticates_both_peers_and_preserves_real_tls_io() -> Result<()> {
    let fixture = Fixture::new(false, false)?;
    let prepared = Prepared::load(
        &fixture.policy,
        Arc::new(TestAuthority::default()),
        Instant::now() + Duration::from_secs(5),
    )
    .await?;
    assert!(roundtrip(&fixture, &prepared, true).await?);
    let public = serde_json::to_value(prepared.identity())?;
    assert_eq!(public["mode"], "tls");
    assert!(public.get("private_key").is_none());
    assert!(!serde_json::to_string(&public)?.contains("PRIVATE KEY"));
    Ok(())
}

/// A separate TLS provider must request the actual client identity on each connection.
#[tokio::test]
#[ignore = "requires an explicitly selected local OpenSSL 3 executable"]
async fn independent_openssl_requires_client_identity_and_observes_both_tls_versions() -> Result<()>
{
    let openssl = PathBuf::from(
        std::env::var_os("NG_IEC61850_OPENSSL")
            .ok_or("select the independent OpenSSL executable")?,
    );
    if !openssl.is_absolute() || !openssl.is_file() {
        return Err("the independent OpenSSL executable must be an absolute local path".into());
    }

    let fixture = Fixture::new(false, false)?;
    let prepared = Prepared::load(
        &fixture.policy,
        Arc::new(TestAuthority::default()),
        Instant::now() + Duration::from_secs(5),
    )
    .await?;
    let server_certificate = fixture.directory.path().join("openssl-server.der");
    fs::write(&server_certificate, fixture.server.as_ref())?;
    let server_key = fixture.directory.path().join("openssl-server-key.der");
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&server_key)?
        .write_all(fixture.server_key.secret_der())?;

    for (flag, version) in [
        ("-tls1_2", rustls::ProtocolVersion::TLSv1_2),
        ("-tls1_3", rustls::ProtocolVersion::TLSv1_3),
    ] {
        let reservation = std::net::TcpListener::bind(("127.0.0.1", 0))?;
        let address = reservation.local_addr()?;
        drop(reservation);
        let diagnostics = fixture.directory.path().join(format!("openssl{flag}.log"));
        let mut peer = Command::new(&openssl)
            .args(["s_server", "-accept", &address.to_string(), flag])
            .args(["-quiet", "-rev", "-naccept", "1", "-Verify", "1"])
            .args(["-verify_return_error", "-crl_check"])
            .arg("-cert")
            .arg(&server_certificate)
            .arg("-key")
            .arg(&server_key)
            .arg("-CAfile")
            .arg(&fixture.policy.trust_anchors[0].path)
            .arg("-CRL")
            .arg(&fixture.policy.revocation_lists[0].path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(fs::File::create(&diagnostics)?)
            .spawn()?;

        let exchange = tokio::time::timeout(Duration::from_secs(6), async {
            let stream = loop {
                match TcpStream::connect(address).await {
                    Ok(socket) => break socket,
                    Err(error) if error.kind() == io::ErrorKind::ConnectionRefused => {
                        if peer.try_wait()?.is_some() {
                            return Err("the independent OpenSSL peer exited before binding".into());
                        }
                        tokio::time::sleep(Duration::from_millis(20)).await;
                    }
                    Err(error) => return Err(error.into()),
                }
            };
            let (configuration, selection) = prepared.attempt();
            let mut stream = TlsConnector::from(configuration)
                .connect(
                    prepared.server_name.clone(),
                    MeteredStream::new(stream, Arc::new(NoopSouthwardTransportMeter)),
                )
                .await?;
            selection.require_selected()?;
            if stream.get_ref().1.protocol_version() != Some(version) {
                return Err("the negotiated TLS version differs from the independent peer".into());
            }
            stream.write_all(b"MMS!\n").await?;
            let mut echoed = [0; 5];
            stream.read_exact(&mut echoed).await?;
            if &echoed != b"!SMM\n" {
                return Err("the encrypted echo returned unexpected bytes".into());
            }
            stream.shutdown().await?;
            Ok::<_, Box<dyn Error>>(())
        })
        .await;

        let joined = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                if let Some(status) = peer.try_wait()? {
                    return Ok::<_, io::Error>(status);
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await;
        if joined.is_err() && peer.try_wait()?.is_none() {
            peer.kill()?;
            peer.wait()?;
        }
        if !matches!(exchange, Ok(Ok(()))) {
            let mut output = String::new();
            fs::File::open(diagnostics)?
                .take(4096)
                .read_to_string(&mut output)?;
            return Err(format!("OpenSSL {flag} exchange failed: {exchange:?}\n{output}").into());
        }
        if !joined??.success() {
            return Err("the independent OpenSSL peer did not exit cleanly".into());
        }
    }
    Ok(())
}

#[tokio::test]
async fn server_only_tls_cannot_supply_mutual_authentication_evidence() -> Result<()> {
    let fixture = Fixture::new(false, false)?;
    let prepared = Prepared::load(
        &fixture.policy,
        Arc::new(TestAuthority::default()),
        Instant::now() + Duration::from_secs(5),
    )
    .await?;
    assert!(!roundtrip(&fixture, &prepared, false).await?);
    let (_, fresh) = prepared.attempt();
    assert!(
        fresh.require_selected().is_err(),
        "another connection cannot inherit prior evidence"
    );
    Ok(())
}

#[tokio::test]
async fn expired_client_and_changed_originals_cannot_be_used_for_a_new_association() -> Result<()> {
    let expired = Fixture::new(false, true)?;
    assert!(Prepared::load(
        &expired.policy,
        Arc::new(TestAuthority::default()),
        Instant::now() + Duration::from_secs(5)
    )
    .await
    .is_err());
    let fixture = Fixture::new(false, false)?;
    let prepared = Prepared::load(
        &fixture.policy,
        Arc::new(TestAuthority::default()),
        Instant::now() + Duration::from_secs(5),
    )
    .await?;
    fs::write(&fixture.policy.trust_anchors[0].path, b"changed material")?;
    assert!(prepared.check_files().await.is_err());
    assert!(Prepared::load(
        &fixture.policy,
        Arc::new(TestAuthority::default()),
        Instant::now() + Duration::from_secs(5)
    )
    .await
    .is_err());
    Ok(())
}

#[tokio::test]
async fn complete_material_limits_and_private_file_permissions_are_enforced() -> Result<()> {
    let mut fixture = Fixture::new(false, false)?;
    fixture.policy.limits.max_file_bytes = 1024;
    fixture.policy.limits.max_material_bytes = 1024;
    assert!(Prepared::load(
        &fixture.policy,
        Arc::new(TestAuthority::default()),
        Instant::now() + Duration::from_secs(5)
    )
    .await
    .is_err());
    #[cfg(unix)]
    {
        fixture.policy.limits = TlsLimits::default();
        fs::set_permissions(
            &fixture.policy.private_key.path,
            fs::Permissions::from_mode(0o644),
        )?;
        assert!(Prepared::load(
            &fixture.policy,
            Arc::new(TestAuthority::default()),
            Instant::now() + Duration::from_secs(5)
        )
        .await
        .is_err());
    }
    Ok(())
}

#[test]
fn pem_roles_and_surrounding_content_do_not_cross_material_boundaries() -> Result<()> {
    let fixture = Fixture::new(false, false)?;
    let key = fs::read(&fixture.policy.private_key.path)?;
    assert!(parse_certificates(&key, &fixture.policy, &mut 0).is_err());
    let mut certificate = fs::read(&fixture.policy.client_certificate.path)?;
    certificate.extend_from_slice(b"unexpected tail");
    assert!(parse_certificates(&certificate, &fixture.policy, &mut 0).is_err());
    assert!(fixture.directory.path().is_dir());
    Ok(())
}

/// An ASN.1 decoder must reject truncated or trailing certificate content.
#[test]
fn malformed_certificate_cannot_supply_a_validity_interval() {
    let mut validity = Validity::default();
    assert!(validity
        .include_certificate(&CertificateDer::from(vec![0x30, 0]))
        .is_err());
}

/// Lost waiters cannot release ownership, admit duplicate IO or renew its original deadline.
#[tokio::test]
async fn cancelled_material_waiter_retains_one_task_and_shutdown_joins_real_completion(
) -> Result<()> {
    let mut work = Work::default();
    let cancel = ng_gateway_sdk::cancellation::Cancellation::from(CancellationToken::new());
    let (finish, completion) = tokio::sync::oneshot::channel();
    let original = Duration::from_millis(500);
    let caller = Instant::now() + Duration::from_millis(100);
    let first = work
        .wait(
            |_| async move {
                completion
                    .await
                    .map_err(|_| config_error("fixture completion closed"))?;
                Ok(())
            },
            original,
            &cancel,
            caller,
        )
        .await;
    assert!(
        matches!(first, Err(DriverError::ConfigurationError(message)) if message.contains("original deadline"))
    );
    assert!(
        work.task.is_some(),
        "the IO completion remains owned after timeout"
    );
    let deadline = work.deadline;
    assert_eq!(deadline, Some(caller));
    let resumed = work
        .wait(
            |_| async { Err(config_error("a duplicate operation was polled")) },
            Duration::from_secs(5),
            &cancel,
            Instant::now() + Duration::from_secs(5),
        )
        .await;
    assert!(
        matches!(resumed, Err(DriverError::ConfigurationError(message)) if message.contains("original deadline"))
    );
    assert_eq!(work.deadline, deadline);
    assert!(work.task.is_some());
    assert!(matches!(
        work.shutdown(Duration::from_millis(1)).await,
        Err(DriverError::ShutdownIncomplete { .. })
    ));
    assert!(work.task.is_some());
    finish
        .send(())
        .map_err(|_| "fixture task was detached or abandoned")?;
    work.shutdown(Duration::from_secs(1)).await?;
    assert!(work.task.is_none());
    Ok(())
}

/// The connector seals future bootstrap, while its original exact material remains observable.
#[tokio::test]
async fn connector_material_bootstrap_is_reused_and_retirement_seals_future_io() -> Result<()> {
    let fixture = Fixture::new(false, false)?;
    let material = Material::new(&fixture.policy, Arc::new(TestAuthority::default()));
    let cancel = CancellationToken::new();
    let deadline = Instant::now() + Duration::from_secs(1);
    let original = material.prepare(&cancel, deadline).await?;
    let again = material.prepare(&cancel, deadline).await?;
    assert!(Arc::ptr_eq(&original, &again));
    material.shutdown().await?;
    assert!(matches!(
        material.prepare(&cancel, deadline).await,
        Err(DriverError::ServiceUnavailable)
    ));
    assert!(original.stopping.load(Ordering::Acquire));
    Ok(())
}

/// An authenticated TLS connection cannot continue application IO after its real leaf expiry.
#[tokio::test]
async fn live_tls_certificate_expiry_fences_application_io_and_joins_the_peer() -> Result<()> {
    let fixture = Fixture::with_lifetime(false, false, TimeDuration::seconds(5))?;
    let authority: Arc<dyn ng_gateway_sdk::revocation::Authority> =
        Arc::new(TestAuthority::default());
    let prepared = Prepared::load(
        &fixture.policy,
        Arc::clone(&authority),
        Instant::now() + Duration::from_secs(5),
    )
    .await?;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let acceptor = TlsAcceptor::from(Arc::new(fixture.server_config(true)?));
    let peer = tokio::spawn(async move {
        let (socket, _) = listener.accept().await?;
        let mut io = acceptor.accept(socket).await?;
        io.write_all(b"B").await?;
        let mut byte = [0u8; 1];
        assert_eq!(io.read(&mut byte).await?, 0);
        Ok::<_, std::io::Error>(())
    });
    let (configuration, evidence) = prepared.attempt();
    let socket = TcpStream::connect(address).await?;
    let io = TlsConnector::from(configuration)
        .connect(
            prepared.server_name.clone(),
            MeteredStream::new(socket, Arc::new(NoopSouthwardTransportMeter)),
        )
        .await?;
    evidence.require_selected()?;
    let security = prepared.peer(
        io.get_ref()
            .1
            .peer_certificates()
            .ok_or("peer certificate is absent")?,
        &authority,
    )?;
    let cancel = CancellationToken::new();
    security
        .check(&cancel, Instant::now() + Duration::from_secs(1))
        .await?;
    let mut io = crate::stream::Stream::Tls {
        io: Box::new(io),
        security: Arc::clone(&security),
    };
    let mut byte = [0u8; 1];
    io.read_exact(&mut byte).await?;
    assert_eq!(byte, *b"B");
    let remaining = u64::try_from(security.validity.expires.saturating_sub(current_seconds()?))?;
    tokio::time::sleep(Duration::from_secs(remaining) + Duration::from_millis(20)).await;
    assert!(matches!(
        security
            .check(&cancel, Instant::now() + Duration::from_secs(1))
            .await,
        Err(DriverError::ConfigurationError(_))
    ));
    let error = io
        .write_all(b"X")
        .await
        .err()
        .ok_or("expired application IO was accepted")?;
    assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied);
    io.shutdown().await?;
    drop(io);
    peer.await??;
    Ok(())
}

/// A FIFO or final-component symlink cannot turn bounded material admission into blocking open.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[tokio::test]
async fn tls_material_rejects_special_files_and_symlink_references() -> Result<()> {
    let mut fixture = Fixture::new(false, false)?;
    let original = fixture.policy.private_key.clone();
    let link = fixture.directory.path().join("key-link.pem");
    std::os::unix::fs::symlink(&original.path, &link)?;
    fixture.policy.private_key.path = link;
    assert!(Prepared::load(
        &fixture.policy,
        Arc::new(TestAuthority::default()),
        Instant::now() + Duration::from_secs(5)
    )
    .await
    .is_err());
    let fifo = fixture.directory.path().join("key-fifo");
    nix::unistd::mkfifo(
        &fifo,
        nix::sys::stat::Mode::S_IRUSR | nix::sys::stat::Mode::S_IWUSR,
    )?;
    fixture.policy.private_key.path = fifo;
    assert!(tokio::time::timeout(
        Duration::from_secs(1),
        Prepared::load(
            &fixture.policy,
            Arc::new(TestAuthority::default()),
            Instant::now() + Duration::from_secs(5)
        )
    )
    .await?
    .is_err());
    Ok(())
}

/// POSIX 0600 alone cannot grant a Darwin key admission when an extended ACL exists.
#[cfg(target_os = "macos")]
#[tokio::test]
async fn darwin_tls_private_keys_require_private_parent_and_no_extended_acl() -> Result<()> {
    let fixture = Fixture::new(false, false)?;
    Prepared::load(
        &fixture.policy,
        Arc::new(TestAuthority::default()),
        Instant::now() + Duration::from_secs(5),
    )
    .await?;
    exacl::setfacl(
        &[&fixture.policy.private_key.path],
        &[exacl::AclEntry::allow_group(
            "everyone",
            exacl::Perm::READ,
            None,
        )],
        None,
    )?;
    assert_eq!(
        fs::metadata(&fixture.policy.private_key.path)?
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    assert!(
        matches!(Prepared::load(&fixture.policy, Arc::new(TestAuthority::default()), Instant::now() + Duration::from_secs(5)).await,
        Err(DriverError::ConfigurationError(message)) if message.contains("ACL"))
    );
    exacl::setfacl(&[&fixture.policy.private_key.path], &[], None)?;
    Prepared::load(
        &fixture.policy,
        Arc::new(TestAuthority::default()),
        Instant::now() + Duration::from_secs(5),
    )
    .await?;
    fs::set_permissions(fixture.directory.path(), fs::Permissions::from_mode(0o755))?;
    assert!(
        matches!(Prepared::load(&fixture.policy, Arc::new(TestAuthority::default()), Instant::now() + Duration::from_secs(5)).await,
        Err(DriverError::ConfigurationError(message)) if message.contains("private directory"))
    );
    fs::set_permissions(fixture.directory.path(), fs::Permissions::from_mode(0o700))?;
    exacl::setfacl(
        &[fixture.directory.path()],
        &[exacl::AclEntry::allow_group(
            "everyone",
            exacl::Perm::READ,
            None,
        )],
        None,
    )?;
    assert!(
        matches!(Prepared::load(&fixture.policy, Arc::new(TestAuthority::default()), Instant::now() + Duration::from_secs(5)).await,
        Err(DriverError::ConfigurationError(message)) if message.contains("directory"))
    );
    exacl::setfacl(&[fixture.directory.path()], &[], None)?;
    Ok(())
}

/// Unit peers have a real in-memory floor; production always injects the durable host authority.
#[derive(Default)]
struct TestAuthority {
    floors: std::sync::Mutex<
        std::collections::BTreeMap<[u8; 32], ng_gateway_sdk::revocation::CrlGeneration>,
    >,
}
#[async_trait::async_trait]
impl ng_gateway_sdk::revocation::Authority for TestAuthority {
    fn check(&self, generations: &[ng_gateway_sdk::revocation::CrlGeneration]) -> DriverResult<()> {
        let floors = self
            .floors
            .lock()
            .map_err(|_| config_error("fixture floor is poisoned"))?;
        for candidate in generations {
            candidate.validate(current_seconds()?)?;
            if let Some(previous) = floors.get(&candidate.scope) {
                if candidate.number < previous.number
                    || (candidate.number == previous.number && candidate != previous)
                {
                    return Err(config_error("fixture CRL generation rollback or conflict"));
                }
            }
        }
        Ok(())
    }

    async fn admit(
        &self,
        generations: Vec<ng_gateway_sdk::revocation::CrlGeneration>,
        context: ng_gateway_sdk::revocation::Context,
    ) -> DriverResult<()> {
        if context.cancel.is_cancelled() || Instant::now() >= context.deadline {
            return Err(DriverError::ServiceUnavailable);
        }
        let mut floors = self
            .floors
            .lock()
            .map_err(|_| config_error("fixture floor is poisoned"))?;
        for candidate in &generations {
            candidate.validate(current_seconds()?)?;
            if let Some(previous) = floors.get(&candidate.scope) {
                if candidate.number < previous.number
                    || (candidate.number == previous.number && candidate != previous)
                {
                    return Err(config_error("fixture CRL generation rollback or conflict"));
                }
            }
        }
        for candidate in generations {
            floors.insert(candidate.scope, candidate);
        }
        Ok(())
    }
}

/// Pinned file hashes cannot turn a forged CRL signature into host revocation knowledge.
#[tokio::test]
async fn forged_crl_signature_and_wrong_signer_cannot_advance_host_knowledge() -> Result<()> {
    let mut fixture = Fixture::new(false, false)?;
    let mut der = fixture.crl.as_ref().to_vec();
    let last = der.last_mut().ok_or("fixture CRL is empty")?;
    *last ^= 1;
    let pem = format!(
        "-----BEGIN X509 CRL-----\n{}\n-----END X509 CRL-----\n",
        base64::engine::general_purpose::STANDARD.encode(&der)
    );
    fs::write(&fixture.policy.revocation_lists[0].path, &pem)?;
    fixture.policy.revocation_lists[0].sha256 = hex::encode(Sha256::digest(pem.as_bytes()));
    let authority = Arc::new(TestAuthority::default());
    let result = Prepared::load(
        &fixture.policy,
        Arc::clone(&authority) as Arc<dyn ng_gateway_sdk::revocation::Authority>,
        Instant::now() + Duration::from_secs(5),
    )
    .await;
    assert!(
        matches!(result,Err(DriverError::ConfigurationError(message)) if message.contains("signature"))
    );
    assert!(authority
        .floors
        .lock()
        .map_err(|_| "fixture floor poisoned")?
        .is_empty());
    let mut wrong = Fixture::new(false, false)?;
    let other = Fixture::new(false, false)?;
    wrong.policy.revocation_issuers = other.policy.revocation_issuers.clone();
    assert!(Prepared::load(
        &wrong.policy,
        Arc::new(TestAuthority::default()),
        Instant::now() + Duration::from_secs(5)
    )
    .await
    .is_err());
    Ok(())
}

#[tokio::test]
async fn compilation_is_read_only_and_requires_exact_policy_for_resource_reuse() -> Result<()> {
    let fixture = Fixture::new(false, false)?;
    let comparison = Arc::new(TestAuthority::default());
    let authority = Arc::new(TestAuthority::default());
    let prepared = Prepared::load(
        &fixture.policy,
        Arc::clone(&comparison) as Arc<dyn ng_gateway_sdk::revocation::Authority>,
        Instant::now() + Duration::from_secs(5),
    )
    .await?;
    assert!(authority
        .floors
        .lock()
        .map_err(|_| "fixture floor poisoned")?
        .is_empty());
    assert!(
        prepared.retained_bytes
            < fixture
                .policy
                .material_envelope_bytes(fixture.policy.limits.max_material_bytes)?
    );
    let material = ng_gateway_sdk::southward::preparation::Prepared::new(
        Arc::clone(&prepared) as Arc<dyn ng_gateway_sdk::southward::preparation::Resources>,
        Arc::new(()),
    );
    let model = ng_gateway_sdk::southward::model::ChannelModel {
        id: 1,
        driver_id: 1,
        name: "material-policy".into(),
        collection_type: ng_gateway_sdk::southward::types::CollectionType::Collection,
        period: Some(1000),
        report_type: ng_gateway_sdk::southward::types::ReportType::Change,
        status: ng_gateway_sdk::southward::types::Status::Enabled,
        connection_policy: ng_gateway_sdk::southward::model::ConnectionPolicy::default(),
        driver_config: serde_json::json!({ "protocol": "mms", "association": {}, "transport": { "kind": "tls", "host": "127.0.0.1", "port": 102, "security": fixture.policy } }),
    };
    let mut channel = crate::converter::Iec61850Converter.convert_runtime_channel(model.clone())?;
    let typed = channel
        .downcast_ref::<crate::model::MmsChannel>()
        .ok_or("MMS runtime channel")?;
    let owner = Material::from_prepared(
        material.clone(),
        typed,
        Arc::clone(&authority) as Arc<dyn ng_gateway_sdk::revocation::Authority>,
    )?;
    owner
        .inspect(
            &ng_gateway_sdk::cancellation::Cancellation::from(CancellationToken::new()),
            Instant::now() + Duration::from_secs(5),
        )
        .await?;
    assert!(authority
        .floors
        .lock()
        .map_err(|_| "fixture floor poisoned")?
        .is_empty());
    owner
        .prepare(
            &CancellationToken::new(),
            Instant::now() + Duration::from_secs(5),
        )
        .await?;
    assert_eq!(
        authority
            .floors
            .lock()
            .map_err(|_| "fixture floor poisoned")?
            .len(),
        1
    );
    assert!(comparison
        .floors
        .lock()
        .map_err(|_| "fixture comparison floor poisoned")?
        .is_empty());
    owner.shutdown().await?;
    let mut changed = model;
    changed.driver_config["transport"]["security"]["serverName"] = "different.example.test".into();
    channel = crate::converter::Iec61850Converter.convert_runtime_channel(changed)?;
    let typed = channel
        .downcast_ref::<crate::model::MmsChannel>()
        .ok_or("MMS runtime channel")?;
    assert!(Material::from_prepared(material, typed, authority).is_err());
    Ok(())
}

#[tokio::test]
async fn compiler_rejects_revoked_local_identity_and_inconsistent_client_chain_before_admission(
) -> Result<()> {
    let revoked = Fixture::with_revoked_serial(false, TimeDuration::days(1), Some(1))?;
    let authority = Arc::new(TestAuthority::default());
    assert!(
        matches!(Prepared::load(&revoked.policy, Arc::clone(&authority) as Arc<dyn ng_gateway_sdk::revocation::Authority>, Instant::now() + Duration::from_secs(5)).await,
        Err(DriverError::ConfigurationError(message)) if message.contains("local client certificate chain is revoked"))
    );
    assert!(authority
        .floors
        .lock()
        .map_err(|_| "fixture floor poisoned")?
        .is_empty());
    let mut fixture = Fixture::new(false, false)?;
    let other = Fixture::new(false, false)?;
    let original = fs::read(&fixture.policy.client_certificate.path)?;
    let pem = |der: &[u8]| {
        format!(
            "-----BEGIN CERTIFICATE-----\n{}\n-----END CERTIFICATE-----\n",
            base64::engine::general_purpose::STANDARD.encode(der)
        )
    };
    let wrong = [original.as_slice(), pem(other.root.as_ref()).as_bytes()].concat();
    fs::write(&fixture.policy.client_certificate.path, &wrong)?;
    fixture.policy.client_certificate.sha256 = hex::encode(Sha256::digest(&wrong));
    assert!(
        matches!(Prepared::load(&fixture.policy, Arc::new(TestAuthority::default()), Instant::now() + Duration::from_secs(5)).await,
        Err(DriverError::ConfigurationError(message)) if message.contains("chain signature or issuer"))
    );
    let correct = [original.as_slice(), pem(fixture.root.as_ref()).as_bytes()].concat();
    fs::write(&fixture.policy.client_certificate.path, &correct)?;
    fixture.policy.client_certificate.sha256 = hex::encode(Sha256::digest(&correct));
    Prepared::load(
        &fixture.policy,
        Arc::new(TestAuthority::default()),
        Instant::now() + Duration::from_secs(5),
    )
    .await?;
    Ok(())
}

#[tokio::test]
async fn compiler_rejects_expired_original_authority_before_file_or_cpu_work() -> Result<()> {
    let fixture = Fixture::new(false, false)?;
    assert!(matches!(
        Prepared::load(
            &fixture.policy,
            Arc::new(TestAuthority::default()),
            Instant::now() - Duration::from_millis(1)
        )
        .await,
        Err(DriverError::Timeout(_))
    ));
    Ok(())
}
