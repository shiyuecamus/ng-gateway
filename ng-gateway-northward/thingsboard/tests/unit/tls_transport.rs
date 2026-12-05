use super::{
    receipt, trust, IdentityFiles, NetworkOptions, Preparation, TransportInput, TransportPurpose,
    TransportSettings,
};
use crate::{
    config::{CommunicationConfig, ConnectionConfig, ProvisionMethod, ThingsBoardPluginConfig},
    identity::{tests::MemoryStore, ClientIdentities},
    mqtt::connect_mqtt_client,
    provision::{
        attempt::ProvisionAttempt, store::CredentialStore, ProvisionCredentials, ProvisionRequest,
    },
};
use base64::{engine::general_purpose, Engine};
use ng_gateway_plugin_runtime::budget::native_budget;
use ng_gateway_runtime::{admission::ByteBudget, allocation::Shared};
use ng_gateway_sdk::admission::ByteBudget as SdkBudget;
use rcgen::{
    BasicConstraints, CertificateParams, CertifiedIssuer, ExtendedKeyUsagePurpose, IsCa, KeyPair,
    KeyUsagePurpose,
};
use rumqttc::{
    tokio_rustls::{
        rustls::{
            self,
            pki_types::{pem::PemObject, PrivateKeyDer},
        },
        TlsAcceptor,
    },
    AsyncClient, Event, MqttOptions, Packet, PublishOptions, PublishResult, QoS,
};
use rustls::{crypto::aws_lc_rs, server::WebPkiClientVerifier, RootCertStore, ServerConfig};
use rustls_native_certs::CertificateResult;
use serde_json::Value;
use sha2::{Digest, Sha256};
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
use std::{
    env,
    error::Error,
    fs::{self, OpenOptions},
    io::{Error as IoError, ErrorKind as StdErrorKind, Write},
    path::{Path, PathBuf},
    str as std_str,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc,
    },
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::TcpListener,
    process::Command,
    sync::{oneshot, Notify},
    time::{self, timeout},
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

type TestResult<T = ()> = Result<T, Box<dyn Error + Send + Sync>>;

struct Fixture {
    directory: PathBuf,
    ca: String,
    certificate: String,
    key: String,
    server: Arc<ServerConfig>,
}

impl Fixture {
    fn new(require_client: bool) -> TestResult<Self> {
        let directory =
            env::temp_dir().join(format!("ng-mqtt-owned-tls-{}", Uuid::new_v4().simple()));
        fs::create_dir(&directory)?;
        let mut ca_params = CertificateParams::default();
        ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        ca_params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
        let issuer = CertifiedIssuer::self_signed(ca_params, KeyPair::generate()?)?;
        let server_key = KeyPair::generate()?;
        let mut params = CertificateParams::new(vec!["mqtt.fixture".into()])?;
        params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
        let server_cert = params.signed_by(&server_key, &issuer)?;
        let client_key = KeyPair::generate()?;
        let mut params = CertificateParams::new(vec!["client.fixture".into()])?;
        params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ClientAuth];
        let client_cert = params.signed_by(&client_key, &issuer)?;
        let ca = directory.join("ca.pem");
        let certificate = directory.join("client.pem");
        let key = directory.join("client.key");
        for (path, text) in [
            (&ca, issuer.pem()),
            (&certificate, client_cert.pem()),
            (&key, client_key.serialize_pem()),
        ] {
            let mut options = OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            options.mode(0o600);
            let mut file = options.open(path)?;
            file.write_all(text.as_bytes())?;
        }
        let provider = Arc::new(aws_lc_rs::default_provider());
        let builder = ServerConfig::builder_with_provider(Arc::clone(&provider))
            .with_safe_default_protocol_versions()?;
        let builder = if require_client {
            let mut roots = RootCertStore::empty();
            roots.add(issuer.der().clone())?;
            let verifier =
                WebPkiClientVerifier::builder_with_provider(Arc::new(roots), provider).build()?;
            builder.with_client_cert_verifier(verifier)
        } else {
            builder.with_no_client_auth()
        };
        let server = builder.with_single_cert(
            vec![server_cert.der().clone(), issuer.der().clone()],
            PrivateKeyDer::from_pem_slice(server_key.serialize_pem().as_bytes())?,
        )?;
        Ok(Self {
            directory,
            ca: ca.to_string_lossy().into_owned(),
            certificate: certificate.to_string_lossy().into_owned(),
            key: key.to_string_lossy().into_owned(),
            server: Arc::new(server),
        })
    }

    fn input(&self, port: u16, client: bool) -> TransportInput {
        TransportInput {
            host: "127.0.0.1".into(),
            port,
            ca_file: Some(self.ca.clone().into()),
            settings: TransportSettings {
                tls: true,
                ca_path: Some(self.ca.clone()),
                server_name: Some("mqtt.fixture".into()),
                ..TransportSettings::default()
            },
            identity: client.then(|| IdentityFiles {
                certificate: self.certificate.clone().into(),
                private_key: self.key.clone().into(),
            }),
        }
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        if let Err(error) = fs::remove_dir_all(&self.directory) {
            eprintln!("owned TLS fixture cleanup failed: {error}");
        }
    }
}

/// Execute with an isolated process environment instead of mutating the running test host.
async fn trust_case(
    mode: &str,
    file: Option<&Path>,
    dirs: &[&Path],
    limit: usize,
    port: u16,
    configured: Option<&Path>,
) -> TestResult<String> {
    let mut command = Command::new(env::current_exe()?);
    command
        .args([
            "--exact",
            "tls_transport::tests::platform_trust_file_and_system_sources",
            "--nocapture",
        ])
        .env_remove("SSL_CERT_FILE")
        .env_remove("SSL_CERT_DIR")
        .env_remove("NG_THINGSBOARD_TRUST_EXPLICIT_CA")
        .env("NG_THINGSBOARD_TRUST_CASE", mode)
        .env("NG_THINGSBOARD_TRUST_LIMIT", limit.to_string())
        .env("NG_THINGSBOARD_TRUST_PORT", port.to_string())
        .kill_on_drop(true);
    if let Some(file) = file {
        command.env("SSL_CERT_FILE", file);
    }
    if !dirs.is_empty() {
        command.env("SSL_CERT_DIR", env::join_paths(dirs)?);
    }
    if let Some(configured) = configured {
        command.env("NG_THINGSBOARD_TRUST_EXPLICIT_CA", configured);
    }
    let result = timeout(Duration::from_secs(15), command.output()).await??;
    if !result.status.success() {
        return Err(IoError::other(format!(
            "platform trust case {mode} failed\n{}\n{}",
            String::from_utf8_lossy(&result.stdout),
            String::from_utf8_lossy(&result.stderr),
        ))
        .into());
    }
    Ok(String::from_utf8(result.stdout)?)
}

/// Read the platform's expected roots in the clean test subprocess.
fn system_trust_reference() -> CertificateResult {
    assert!(env::var_os("SSL_CERT_FILE").is_none());
    assert!(env::var_os("SSL_CERT_DIR").is_none());
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        // Resolve the reference paths with the crate's normal clean-environment probe.
        let paths = openssl_probe::probe();
        let file = paths.cert_file.as_deref();
        let directory = if file.is_none() {
            paths.cert_dir.as_deref()
        } else {
            None
        };
        rustls_native_certs::load_certs_from_paths(file, directory)
    }
    #[cfg(not(all(unix, not(target_os = "macos"))))]
    {
        rustls_native_certs::load_native_certs()
    }
}

/// Run production preparation and its native TLS socket against one selected trust source.
async fn check_trust_case(mode: &str) -> TestResult {
    let original = ByteBudget::try_new(32 * 1024 * 1024)?;
    let baseline = original.used_bytes();
    let settings = TransportSettings {
        tls: true,
        ca_path: env::var("NG_THINGSBOARD_TRUST_EXPLICIT_CA").ok(),
        server_name: Some("mqtt.fixture".into()),
        max_material_bytes: env::var("NG_THINGSBOARD_TRUST_LIMIT")?.parse()?,
        ..TransportSettings::default()
    };
    if matches!(mode, "system" | "system_override") {
        let budget = receipt(&original, 0)?;
        let ready = AtomicBool::new(false);
        let actual = trust::load_platform(&settings, &budget, &ready, &ready)?;
        assert!(!actual.is_empty());
        if mode == "system" {
            let current = system_trust_reference();
            assert!(current.errors.is_empty());
            let expected = current.certs;
            #[cfg(not(windows))]
            let expected = {
                let mut expected = expected;
                expected.sort_unstable_by(|left, right| left.as_ref().cmp(right.as_ref()));
                expected.dedup();
                expected
            };
            assert!(actual == expected);
        }
        let mut hash = Sha256::default();
        for cert in actual {
            Digest::update(&mut hash, (cert.len() as u64).to_be_bytes());
            Digest::update(&mut hash, cert.as_ref());
        }
        let fingerprint = Engine::encode(&general_purpose::STANDARD, Digest::finalize(hash));
        println!("platform roots: {fingerprint}");
        drop(budget);
        assert_eq!(original.used_bytes(), baseline);
        return Ok(());
    }
    let original = SdkBudget::try_new(32 * 1024 * 1024)?;
    let baseline = original.used_bytes();
    let preparation = Arc::new(Preparation::new(original.clone())?);
    let prepared = preparation
        .prepare(TransportInput {
            host: "127.0.0.1".into(),
            port: env::var("NG_THINGSBOARD_TRUST_PORT")?.parse()?,
            ca_file: settings.ca_path.as_ref().map(PathBuf::from),
            settings,
            identity: None,
        })
        .await;
    match mode {
        "peer" => {
            let mut stream = prepared?
                .connect(NetworkOptions::default(), TransportPurpose::Normal)
                .await?;
            stream.write_all(b"Q").await?;
            assert_eq!(stream.read_u8().await?, b'A');
        }
        "environment_ca_refused" => {
            assert!(prepared?
                .connect(NetworkOptions::default(), TransportPurpose::Normal)
                .await
                .is_err());
        }
        "configured" => drop(prepared?),
        "missing" => {
            let error = prepared.err().ok_or("missing explicit CA was admitted")?;
            assert_eq!(error.kind(), StdErrorKind::NotFound);
        }
        "malformed" | "aggregate" => {
            let error = prepared.err().ok_or("invalid explicit CA was admitted")?;
            let expected = match mode {
                "aggregate" => "exceeds configured byte limit",
                _ => "invalid TLS certificate PEM",
            };
            assert!(error.to_string().contains(expected), "{error}");
        }
        _ => return Err("unknown platform trust test case".into()),
    }
    preparation.drain().await?;
    preparation.shutdown().await?;
    drop(preparation);
    assert_eq!(original.used_bytes(), baseline);
    Ok(())
}

#[tokio::test]
async fn platform_trust_file_and_system_sources() -> TestResult {
    if let Ok(mode) = env::var("NG_THINGSBOARD_TRUST_CASE") {
        return check_trust_case(&mode).await;
    }
    let fixture = Fixture::new(false)?;
    let other = Fixture::new(false)?;
    let file = Path::new(&fixture.ca);
    let dir = fixture.directory.join("roots");
    fs::create_dir(&dir)?;
    fs::copy(file, dir.join("environment.pem"))?;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let peer = async {
        let (socket, _) = listener.accept().await?;
        let mut stream = TlsAcceptor::from(Arc::clone(&fixture.server))
            .accept(socket)
            .await?;
        assert_eq!(stream.read_u8().await?, b'Q');
        stream.write_all(b"A").await?;
        TestResult::Ok(())
    };
    let dirs = [dir.as_path()];
    tokio::try_join!(
        trust_case(
            "peer",
            Some(Path::new(&other.ca)),
            &dirs,
            4096,
            port,
            Some(file)
        ),
        peer
    )?;

    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let rejected_peer = async {
        let (socket, _) = listener.accept().await?;
        assert!(TlsAcceptor::from(Arc::clone(&fixture.server))
            .accept(socket)
            .await
            .is_err());
        TestResult::Ok(())
    };
    tokio::try_join!(
        trust_case(
            "environment_ca_refused",
            Some(file),
            &dirs,
            1024 * 1024,
            port,
            None
        ),
        rejected_peer
    )?;

    let malformed = fixture.directory.join("malformed.pem");
    let mut material = fs::read(file)?;
    material.extend_from_slice(b"unexpected trailer\n");
    fs::write(&malformed, material)?;
    let missing = fixture.directory.join("missing.pem");
    trust_case("malformed", None, &[], 4096, 1, Some(&malformed)).await?;
    let inside = fixture.directory.join("embedded-comment.pem");
    let pem = fs::read_to_string(file)?;
    let (header, body) = pem.split_once('\n').ok_or("fixture PEM has no body")?;
    fs::write(&inside, format!("{header}\n# inside a certificate\n{body}"))?;
    trust_case("malformed", None, &[], 4096, 1, Some(&inside)).await?;
    let size = usize::try_from(file.metadata()?.len())?;
    trust_case("aggregate", None, &[], size - 1, 1, Some(file)).await?;
    trust_case("missing", Some(file), &dirs, 4096, 1, Some(&missing)).await?;
    trust_case("configured", Some(&malformed), &[], 4096, 1, Some(file)).await?;
    let baseline = trust_case("system", None, &[], 1024 * 1024, 1, None).await?;
    let baseline = baseline
        .lines()
        .find_map(|line| line.split_once("platform roots: ").map(|(_, roots)| roots))
        .ok_or("system trust worker did not report its root set")?;
    for (file, dirs) in [
        (Some(file), &[][..]),
        (None, &dirs[..]),
        (Some(file), &dirs[..]),
    ] {
        let result = trust_case("system_override", file, dirs, 1024 * 1024, 1, None).await?;
        assert!(
            result
                .lines()
                .filter_map(|line| line.split_once("platform roots: "))
                .any(|(_, roots)| roots == baseline),
            "{result}"
        );
    }
    Ok(())
}

async fn packet<R: AsyncRead + Unpin>(stream: &mut R) -> TestResult<(u8, Vec<u8>)> {
    let kind = stream.read_u8().await?;
    let mut len = 0usize;
    let mut multiplier = 1usize;
    for _ in 0..4 {
        let byte = stream.read_u8().await?;
        len += usize::from(byte & 127) * multiplier;
        if byte & 128 == 0 {
            if len > 4096 {
                return Err("fixture MQTT packet too large".into());
            }
            let mut body = vec![0; len];
            stream.read_exact(&mut body).await?;
            return Ok((kind, body));
        }
        multiplier *= 128;
    }
    Err("invalid fixture MQTT header".into())
}

#[tokio::test]
async fn verified_tls_and_mutual_tls_use_native_mqtt_with_dns_name_override_and_retained_original_work(
) -> TestResult {
    timeout(Duration::from_secs(10),async {
        for mutual in [false,true] {
            let fixture=Fixture::new(mutual)?;let listener=TcpListener::bind("127.0.0.1:0").await?;let address=listener.local_addr()?;
            let server=Arc::clone(&fixture.server);
            let peer=tokio::spawn(async move {
                let (stream,_)=listener.accept().await?;let mut stream=TlsAcceptor::from(server).accept(stream).await?;
                assert_eq!(packet(&mut stream).await?.0>>4,1);stream.write_all(&[0x20,2,0,0]).await?;
                let (kind,body)=packet(&mut stream).await?;assert_eq!(kind>>4,3);assert_eq!((kind>>1)&3,1);
                let topic=usize::from(u16::from_be_bytes([body[0],body[1]]));assert_eq!(&body[2..2+topic],b"probe");assert_eq!(&body[4+topic..],b"payload");
                stream.write_all(&[0x40,2,body[2+topic],body[3+topic]]).await?;
                // Dropping native roots ends the owned stream; rustls may report EOF without close_notify.
                let mut byte=[0;1];let end=stream.read(&mut byte).await;assert!(matches!(end,Ok(0)|Err(_)));TestResult::Ok(())
            });
            let original = SdkBudget::try_new(32 * 1024 * 1024)?;
            let baseline = original.used_bytes();
            let preparation = Arc::new(Preparation::new(original.clone())?);
            let plan = preparation.prepare(fixture.input(address.port(), mutual)).await?;
            assert!(preparation.is_admitted_by(&original));
            assert!(original.used_bytes() > baseline);
            assert_ne!(plan.fingerprint, [0; 32]);
            let mut options=MqttOptions::new("tls-native-fixture",("127.0.0.1",address.port()));plan.apply(&mut options, TransportPurpose::Normal);
            let held=original.used_bytes();drop(plan);assert_eq!(original.used_bytes(),held,"native connector retains admitted TLS material");
            let (client,mut events)=AsyncClient::builder(options).capacity(2).try_build()?;
            let notice=client.try_publish_tracked("probe",b"payload".as_slice(),PublishOptions::new(QoS::AtLeastOnce))?;
            let completed=notice.wait_async();tokio::pin!(completed);
            loop {tokio::select! {result=&mut completed=>{assert!(matches!(result?,PublishResult::Qos1(_)));break;},event=events.poll()=>{event?;}}}
            drop(client);drop(events);peer.await??;preparation.drain().await?;preparation.shutdown().await?;drop(preparation);
            assert_eq!(original.used_bytes(),baseline,"actual socket/config/worker retirement releases original work");
        }
        Ok::<(),Box<dyn Error+Send+Sync>>(())
    }).await??;
    Ok(())
}

#[tokio::test]
async fn wrong_ca_wrong_name_and_missing_client_identity_never_reach_mqtt_connect() -> TestResult {
    timeout(Duration::from_secs(10), async {
        for failure in 0..3 {
            let fixture = Fixture::new(failure == 2)?;
            let other = Fixture::new(false)?;
            let listener = TcpListener::bind("127.0.0.1:0").await?;
            let address = listener.local_addr()?;
            let server = Arc::clone(&fixture.server);
            let peer = tokio::spawn(async move {
                let (stream, _) = listener.accept().await?;
                match TlsAcceptor::from(server).accept(stream).await {
                    Err(_) => Ok::<(), Box<dyn Error + Send + Sync>>(()),
                    Ok(mut stream) => {
                        let mut byte = [0; 1];
                        assert!(
                            !matches!(stream.read(&mut byte).await, Ok(1)),
                            "rejected identity must not deliver MQTT application data"
                        );
                        Ok(())
                    }
                }
            });
            let original = SdkBudget::try_new(32 * 1024 * 1024)?;
            let baseline = original.used_bytes();
            let preparation = Arc::new(Preparation::new(original.clone())?);
            let mut input = fixture.input(address.port(), false);
            if failure == 0 {
                input.ca_file = Some(other.ca.clone().into());
            }
            if failure == 1 {
                input.settings.server_name = Some("wrong.fixture".into());
            }
            let plan = preparation.prepare(input).await?;
            let mut options = MqttOptions::new("rejected-fixture", ("127.0.0.1", address.port()));
            plan.apply(&mut options, TransportPurpose::Normal);
            drop(plan);
            let (client, mut events) = AsyncClient::builder(options).capacity(1).try_build()?;
            assert!(events.poll().await.is_err());
            drop(client);
            drop(events);
            peer.await??;
            preparation.shutdown().await?;
            drop(preparation);
            assert_eq!(original.used_bytes(), baseline);
        }
        Ok::<(), Box<dyn Error + Send + Sync>>(())
    })
    .await??;
    Ok(())
}

#[tokio::test]
async fn malformed_oversized_or_mismatched_material_fails_before_a_native_socket() -> TestResult {
    let fixture = Fixture::new(false)?;
    let other = Fixture::new(false)?;
    let original = SdkBudget::try_new(32 * 1024 * 1024)?;
    let baseline = original.used_bytes();
    let preparation = Arc::new(Preparation::new(original.clone())?);
    for failure in 0..4 {
        let mut input = fixture.input(1883, true);
        match failure {
            0 => {
                input.settings.max_material_bytes = 256;
            }
            1 => {
                input
                    .identity
                    .as_mut()
                    .ok_or("fixture identity missing")?
                    .private_key = other.key.clone().into();
            }
            2 => {
                input.ca_file = Some(fixture.directory.clone());
            }
            _ => {
                input.settings.server_name = Some("bad name".into());
            }
        }
        assert!(preparation.prepare(input).await.is_err());
        preparation.drain().await?;
    }
    preparation.shutdown().await?;
    drop(preparation);
    assert_eq!(original.used_bytes(), baseline);
    Ok(())
}

#[tokio::test]
async fn configured_and_provisioned_pem_must_match_the_complete_document_role() -> TestResult {
    let fixture = Fixture::new(false)?;
    let original = SdkBudget::try_new(32 * 1024 * 1024)?;
    let baseline = original.used_bytes();
    let preparation = Arc::new(Preparation::new(original.clone())?);
    let certificate = fs::read_to_string(&fixture.certificate)?;
    let prepared = preparation.prepare(fixture.input(1883, true)).await?;
    prepared.verify_certificate(&certificate)?;
    assert!(prepared
        .verify_certificate(&format!("{certificate}\n{certificate}"))
        .is_err());
    assert!(prepared
        .verify_certificate(&format!("{certificate}\ntrailer"))
        .is_err());
    drop(prepared);

    let ca = fs::read_to_string(&fixture.ca)?;
    let private_key = fs::read_to_string(&fixture.key)?;
    let wrong_role = "-----BEGIN RSA PRIVATE KEY-----\nAAAA\n-----END RSA PRIVATE KEY-----\n";
    for (path, clean, invalid) in [
        (&fixture.ca, &ca, format!("{ca}\ntrailer")),
        (
            &fixture.certificate,
            &certificate,
            format!("{certificate}\n{wrong_role}"),
        ),
        (
            &fixture.key,
            &private_key,
            format!("{private_key}\n{wrong_role}"),
        ),
    ] {
        fs::write(path, invalid)?;
        assert_eq!(
            preparation
                .prepare(fixture.input(1883, true))
                .await
                .err()
                .map(|error| error.kind()),
            Some(StdErrorKind::InvalidData)
        );
        preparation.drain().await?;
        fs::write(path, clean)?;
    }
    preparation.shutdown().await?;
    drop(preparation);
    assert_eq!(original.used_bytes(), baseline);
    Ok(())
}

#[tokio::test]
async fn preparation_quota_refusal_and_dns_outputs_keep_original_domain_and_close_terminally(
) -> TestResult {
    let original = SdkBudget::try_new(32 * 1024 * 1024)?;
    let baseline = original.used_bytes();
    let preparation = Arc::new(Preparation::new(original.clone())?);
    let pressure = original
        .reserve(original.limit() - baseline)
        .ok_or("fixture pressure admission failed")?;
    let input = TransportInput {
        host: "localhost".into(),
        port: 1883,
        settings: TransportSettings::default(),
        ca_file: None,
        identity: None,
    };
    assert!(preparation.prepare(input.clone()).await.is_err());
    drop(pressure);
    let plan = preparation.prepare(input).await?;
    let before_dns = original.used_bytes();
    let addresses = preparation.resolve(Shared::clone(&plan.input)).await?;
    assert!(!addresses.addresses.is_empty());
    assert!(preparation.is_admitted_by(&original));
    assert!(addresses
        ._receiving
        .is_admitted_by(plan.input.retained().budget()));
    assert!(original.used_bytes() > before_dns);
    drop(addresses);
    drop(plan);
    preparation.shutdown().await?;
    assert!(
        matches!(preparation.prepare(TransportInput {host:"127.0.0.1".into(),port:1883,settings:TransportSettings::default(),ca_file:None,identity:None}).await,Err(error) if error.kind()==StdErrorKind::BrokenPipe)
    );
    drop(preparation);
    assert_eq!(original.used_bytes(), baseline);
    Ok(())
}

#[tokio::test]
async fn cancelled_preparation_waiter_keeps_actual_worker_and_original_credit_until_drain(
) -> TestResult {
    let original = SdkBudget::try_new(8 * 1024 * 1024)?;
    let baseline = original.used_bytes();
    let preparation = Arc::new(Preparation::new(original.clone())?);
    let entered = Arc::new(Notify::new());
    let (release_tx, release_rx) = mpsc::channel();
    let retained = original
        .reserve(4096)
        .ok_or("fixture original work admission")?;
    let task = tokio::spawn({
        let preparation = Arc::clone(&preparation);
        let entered = Arc::clone(&entered);
        let original = original.clone();
        async move {
            preparation
                .run(native_budget(&original)?, move |cancel, _stop| {
                    entered.notify_one();
                    release_rx
                        .recv()
                        .map_err(|_| IoError::other("fixture worker release closed"))?;
                    assert!(cancel.load(Ordering::Acquire));
                    drop(retained);
                    Ok(())
                })
                .await
        }
    });
    entered.notified().await;
    task.abort();
    assert!(task.await.is_err_and(|error| error.is_cancelled()));
    let mut drain = Box::pin(preparation.drain());
    assert!(timeout(Duration::from_millis(20), &mut drain)
        .await
        .is_err());
    assert!(original.used_bytes() > baseline);
    release_tx.send(())?;
    drain.await?;
    preparation.shutdown().await?;
    drop(preparation);
    assert_eq!(original.used_bytes(), baseline);
    Ok(())
}

fn connect_auth(body: &[u8]) -> TestResult<(String, Option<String>, Option<String>)> {
    fn field(body: &[u8], offset: &mut usize) -> TestResult<String> {
        let length = body
            .get(*offset..*offset + 2)
            .ok_or("missing MQTT field length")?;
        let length = usize::from(u16::from_be_bytes([length[0], length[1]]));
        *offset += 2;
        let value = std_str::from_utf8(
            body.get(*offset..*offset + length)
                .ok_or("missing MQTT field")?,
        )?
        .to_owned();
        *offset += length;
        Ok(value)
    }
    let flags = *body.get(7).ok_or("missing CONNECT flags")?;
    let mut offset = 10;
    let client = field(body, &mut offset)?;
    let username = if flags & 0x80 != 0 {
        Some(field(body, &mut offset)?)
    } else {
        None
    };
    let password = if flags & 0x40 != 0 {
        Some(field(body, &mut offset)?)
    } else {
        None
    };
    assert_eq!(offset, body.len());
    Ok((client, username, password))
}

async fn publish_response<W: AsyncWrite + Unpin>(stream: &mut W, value: &Value) -> TestResult {
    let topic = b"/provision/response";
    let payload = serde_json::to_vec(value)?;
    let mut remaining = 2 + topic.len() + payload.len();
    let mut frame = vec![0x30];
    loop {
        let mut digit = (remaining % 128) as u8;
        remaining /= 128;
        if remaining != 0 {
            digit |= 128;
        }
        frame.push(digit);
        if remaining == 0 {
            break;
        }
    }
    frame.extend_from_slice(&(topic.len() as u16).to_be_bytes());
    frame.extend_from_slice(topic);
    frame.extend_from_slice(&payload);
    stream.write_all(&frame).await?;
    Ok(())
}

#[tokio::test]
async fn normal_factory_uses_verified_tls_for_token_basic_and_local_x509_and_retires_work(
) -> TestResult {
    timeout(Duration::from_secs(15), async {
        for mode in 0..5 {
            let fixture = Fixture::new(mode == 2)?;
            let listener = TcpListener::bind("127.0.0.1:0").await?;
            let port = listener.local_addr()?.port();
            let server = Arc::clone(&fixture.server);
            let peer = tokio::spawn(async move {
                let (stream, _) = listener.accept().await?;
                let mut stream = TlsAcceptor::from(server).accept(stream).await?;
                let (kind, body) = packet(&mut stream).await?;
                assert_eq!(kind >> 4, 1);
                let (id, username, password) = connect_auth(&body)?;
                if mode == 4 {
                    assert_eq!(id.len(), 22);
                    assert!(id.bytes().all(|byte| byte.is_ascii_alphanumeric()));
                } else {
                    assert_eq!(id, "normal-factory");
                }
                match mode {
                    0 => {
                        assert_eq!(username.as_deref(), Some("local-issued-token"));
                        assert_eq!(password.as_deref(), Some(""));
                    }
                    1 | 4 => {
                        assert_eq!(username.as_deref(), Some("local-user"));
                        assert_eq!(password.as_deref(), Some("local-password"));
                    }
                    3 => {
                        assert!(username.is_none());
                        assert!(password.is_none());
                    }
                    _ => {
                        assert!(username.is_none());
                        assert!(password.is_none());
                        assert!(stream.get_ref().1.peer_certificates().is_some());
                    }
                }
                stream.write_all(&[0x20, 2, 0, 0]).await?;
                let mut byte = [0; 1];
                assert!(matches!(stream.read(&mut byte).await, Ok(0) | Err(_)));
                TestResult::Ok(())
            });
            let connection = match mode {
                0 => ConnectionConfig::Token {
                    host: "127.0.0.1".into(),
                    port,
                    client_id: Some("normal-factory".into()),
                    access_token: "local-issued-token".into(),
                },
                1 => ConnectionConfig::UsernamePassword {
                    host: "127.0.0.1".into(),
                    port,
                    client_id: Some("normal-factory".into()),
                    username: "local-user".into(),
                    password: "local-password".into(),
                },
                3 | 4 => ConnectionConfig::Provision {
                    host: "127.0.0.1".into(),
                    port,
                    tls_port: port,
                    timeout_ms: 5000,
                    max_retries: 1,
                    retry_delay_ms: 0,
                    provision_device_key: "fixture-key".into(),
                    provision_device_secret: "fixture-secret".into(),
                    provision_method: ProvisionMethod::MqttBasic,
                    cert_path: None,
                    private_key_path: None,
                },
                _ => ConnectionConfig::X509Certificate {
                    host: "127.0.0.1".into(),
                    tls_port: port,
                    client_id: Some("normal-factory".into()),
                    cert_path: fixture.certificate.clone(),
                    private_key_path: fixture.key.clone(),
                },
            };
            let credentials = match mode {
                0 => ProvisionCredentials::AccessToken {
                    token: "local-issued-token".into(),
                },
                1 => ProvisionCredentials::MqttBasic {
                    client_id: "normal-factory".into(),
                    username: "local-user".into(),
                    password: "local-password".into(),
                },
                3 => ProvisionCredentials::MqttBasic {
                    client_id: "normal-factory".into(),
                    username: String::new(),
                    password: String::new(),
                },
                4 => ProvisionCredentials::MqttBasic {
                    client_id: String::new(),
                    username: "local-user".into(),
                    password: "local-password".into(),
                },
                _ => ProvisionCredentials::None,
            };
            let config = Arc::new(ThingsBoardPluginConfig {
                connection,
                communication: CommunicationConfig {
                    transport: fixture.input(port, false).settings,
                    clean_session: true,
                    ..CommunicationConfig::default()
                },
            });
            let original = SdkBudget::try_new(64 * 1024 * 1024)?;
            let baseline = original.used_bytes();
            let identities = ClientIdentities::default();
            let store = MemoryStore::shared();
            let identity = identities
                .resolve(&original, &config.connection, &credentials, &store)
                .await?;
            let (client, mut events) = connect_mqtt_client(
                &config,
                &credentials,
                &identity,
                &identity
                    .preparation
                    .prepare(config.transport_input(true)?)
                    .await?,
            )?;
            assert!(matches!(
                events.poll().await?,
                Event::Incoming(Packet::ConnAck(_))
            ));
            assert!(original.used_bytes() > baseline);
            drop(client);
            drop(events);
            peer.await??;
            identity.preparation.drain().await?;
            identity.protocol.retire()?;
            drop(identity);
            identities.shutdown().await?;
            drop(identities);
            assert_eq!(original.used_bytes(), baseline);
        }
        TestResult::Ok(())
    })
    .await??;
    Ok(())
}

#[tokio::test]
async fn bootstrap_tls_waits_for_suback_and_publish_ack_and_uses_only_local_x509_key() -> TestResult
{
    timeout(Duration::from_secs(15), async {
        for x509 in [false,true] {
            let fixture = Fixture::new(false)?;
            let listener = TcpListener::bind("127.0.0.1:0").await?;
            let port = listener.local_addr()?.port();
            let server = Arc::clone(&fixture.server);
            let certificate = fs::read_to_string(&fixture.certificate)?;
            let expected_certificate = certificate.clone();
            let (seen_tx,seen_rx) = oneshot::channel();
            let (ack_tx,ack_rx) = oneshot::channel();
            let peer = tokio::spawn(async move {
                let (stream,_) = listener.accept().await?;
                let mut stream = TlsAcceptor::from(server).accept(stream).await?;
                assert!(stream.get_ref().1.peer_certificates().is_none(),"bootstrap never offers the local normal identity");
                let (kind,body) = packet(&mut stream).await?;
                assert_eq!(kind>>4,1);
                let (_,username,password)=connect_auth(&body)?;
                assert_eq!(username.as_deref(),Some("provision"));assert_eq!(password.as_deref(),Some(""));
                stream.write_all(&[0x20,2,0,0]).await?;
                let (kind,body)=packet(&mut stream).await?;assert_eq!(kind>>4,8);
                let mut byte=[0;1];
                assert!(timeout(Duration::from_millis(30),stream.read(&mut byte)).await.is_err(),"request must wait for SUBACK");
                stream.write_all(&[0x90,3,body[0],body[1],1]).await?;
                let (kind,body)=packet(&mut stream).await?;assert_eq!(kind>>4,3);assert_eq!((kind>>1)&3,1);
                let topic=usize::from(u16::from_be_bytes([body[0],body[1]]));assert_eq!(&body[2..2+topic],b"/provision/request");
                let id=[body[2+topic],body[3+topic]];
                let request:Value=serde_json::from_slice(&body[4+topic..])?;
                assert_eq!(request["deviceName"],"owned-bootstrap");
                let value=if x509 {
                    let public=request["hash"].as_str().ok_or("missing public certificate")?;
                    assert_eq!(public.trim(),expected_certificate.trim());
                    assert!(!public.contains("PRIVATE KEY"));
                    serde_json::json!({"status":"SUCCESS","credentialsType":"X509_CERTIFICATE","credentialsValue":public})
                } else {serde_json::json!({"status":"SUCCESS","credentialsType":"ACCESS_TOKEN","credentialsValue":"issued-token"})};
                publish_response(&mut stream,&value).await?;
                seen_tx.send(()).map_err(|_|"response observer dropped")?;
                ack_rx.await?;
                stream.write_all(&[0x40,2,id[0],id[1]]).await?;
                assert!(matches!(stream.read(&mut byte).await,Ok(0)|Err(_)));
                TestResult::Ok(())
            });
            let method=if x509 {ProvisionMethod::X509Certificate}else{ProvisionMethod::AccessToken};
            let config=Arc::new(ThingsBoardPluginConfig {connection:ConnectionConfig::Provision {
                host:"127.0.0.1".into(),port,tls_port:port,timeout_ms:5000,max_retries:1,retry_delay_ms:0,
                provision_device_key:"fixture-key".into(),provision_device_secret:"fixture-secret".into(),provision_method:method.clone(),
                cert_path:x509.then(||fixture.certificate.clone()),private_key_path:x509.then(||fixture.key.clone()),
            },communication:CommunicationConfig {transport:fixture.input(port,false).settings,..CommunicationConfig::default()}});
            config.validate()?;
            let original=SdkBudget::try_new(64*1024*1024)?;let baseline=original.used_bytes();
            let identities=ClientIdentities::default();
            let preparation=identities.transport_owner(&original).await?;
            let transport=preparation.prepare(config.transport_input(true)?).await?;
            let local=x509.then(||Arc::clone(&transport));
            let mut request=ProvisionRequest::new("owned-bootstrap".into(),"fixture-key".into(),"fixture-secret".into(),method);
            request.hash=local.as_ref().and_then(|local|local.public_certificate()).map(str::to_owned);
            let store=MemoryStore::shared();let uncertain=AtomicBool::new(false);
            let records=CredentialStore::new(&config,"owned-bootstrap",transport.fingerprint,&store,&original,&uncertain)?;
            let attempt=ProvisionAttempt::new(Arc::clone(&config),original.clone(),Arc::clone(&preparation),&transport)?;
            let cancel=CancellationToken::new();
            let credentials={ let run=attempt.run(&cancel,&request,local.as_ref(),&records);tokio::pin!(run);
            tokio::select! {
                result = &mut run => {
                    result?;
                    return Err("bootstrap completed before peer ACK".into());
                },
                seen = seen_rx => seen?,
            };
            tokio::select! {
                result = &mut run => {
                    result?;
                    return Err("response without request PUBACK completed".into());
                },
                _ = time::sleep(Duration::from_millis(30)) => {},
            };
            ack_tx.send(()).map_err(|_|"ACK peer dropped")?;
            run.await? };
            if x509 {assert!(matches!(&*credentials,ProvisionCredentials::X509Certificate {certificate:returned} if returned.trim()==certificate.trim()));}
            else {assert!(matches!(&*credentials,ProvisionCredentials::AccessToken {token} if token=="issued-token"));}
            assert!(credentials.retained().receiving.is_admitted_by(&original));
            drop(credentials);peer.await??;drop(local);drop(transport);
            identities.shutdown().await?;drop(preparation);drop(identities);
            assert_eq!(original.used_bytes(),baseline);
        }
        TestResult::Ok(())
    }).await??;
    Ok(())
}
