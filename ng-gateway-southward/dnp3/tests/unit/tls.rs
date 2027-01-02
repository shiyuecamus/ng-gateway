//! Exercise preparation with real file admission and the native master with a local TLS peer.

use self::Expected::{
    Authenticated, BadCertificate, NoCertificateRequest, ProtocolVersionRejected,
};
use super::{
    Context, Dnp3Channel, Dnp3Connection, Dnp3TlsFile,
    Dnp3TlsMinimum::{self, Tls12, Tls13},
    Dnp3TlsSecurity, DriverError, PreparedTls, Resources,
};
use anyhow::{anyhow, Context as _, Result};
use dnp3::{
    app::{ConnectStrategy, Listener, MaybeAsync},
    link::{EndpointAddress, LinkErrorMode},
    master::{control::OwnedMaster, MasterBuilder, MasterChannelConfig},
    tcp::{ClientState, EndpointList},
};
use ng_gateway_sdk::{
    admission::ByteBudget,
    engineering,
    installation::InstallationRoot,
    revocation,
    southward::{
        model::ConnectionPolicy,
        preparation::Prepared,
        types::{CollectionType, ReportType, Status},
    },
};
use pem_rfc7468::{encode_string, LineEnding};
use rcgen::{
    BasicConstraints, Certificate, CertificateParams, CertifiedIssuer, DnType, IsCa, KeyPair,
    PKCS_RSA_SHA256,
};
use rustls::{
    client::Resumption,
    crypto::{aws_lc_rs, CryptoProvider},
    server::WebPkiClientVerifier,
    version::{TLS12, TLS13},
    AlertDescription, HandshakeKind, PeerIncompatible, RootCertStore, ServerConfig,
    SupportedProtocolVersion,
};
use rustls_pki_types::ServerName;
use sha2::{Digest, Sha256};
use std::{
    fs::{OpenOptions, Permissions},
    io::Write,
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{
    io::{duplex, AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
    sync::oneshot,
    time::timeout,
};
use tokio_rustls::{TlsAcceptor, TlsConnector};
use tokio_util::sync::CancellationToken;
use x509_parser::der_parser::der::parse_der_sequence;

const DNS: &str = "station.test";
const TIMEOUT: Duration = Duration::from_secs(5);

struct Pki {
    ca: CertifiedIssuer<'static, KeyPair>,
    client: Certificate,
    key: KeyPair,
}

impl Pki {
    fn new() -> Result<Self> {
        let mut params = CertificateParams::default();
        params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        params
            .distinguished_name
            .push(DnType::CommonName, "Test CA");
        let ca = CertifiedIssuer::self_signed(params, KeyPair::generate()?)?;
        let key = KeyPair::generate()?;
        let client = CertificateParams::default().signed_by(&key, &ca)?;
        Ok(Self { ca, client, key })
    }

    fn server(
        &self,
        san: Option<&str>,
        version: &'static SupportedProtocolVersion,
        require_client: bool,
    ) -> Result<Arc<ServerConfig>> {
        let mut params =
            CertificateParams::new(san.into_iter().map(str::to_owned).collect::<Vec<_>>())?;
        params.distinguished_name.push(DnType::CommonName, DNS);
        let key = KeyPair::generate()?;
        let cert = params.signed_by(&key, &self.ca)?;
        let provider = Arc::new(aws_lc_rs::default_provider());
        let builder = ServerConfig::builder_with_provider(Arc::clone(&provider))
            .with_protocol_versions(&[version])?;
        let builder = if require_client {
            let mut roots = RootCertStore::empty();
            roots.add(self.ca.der().clone())?;
            let verifier =
                WebPkiClientVerifier::builder_with_provider(Arc::new(roots), provider).build()?;
            builder.with_client_cert_verifier(verifier)
        } else {
            builder.with_no_client_auth()
        };
        Ok(Arc::new(
            builder.with_single_cert(vec![cert.into()], key.into())?,
        ))
    }

    async fn prepare(&self, name: &str, minimum: Dnp3TlsMinimum) -> Result<Arc<PreparedTls>> {
        prepare(
            name,
            minimum,
            &self.ca.pem(),
            &self.client.pem(),
            &self.key.serialize_pem(),
        )
        .await
    }
}

async fn prepare(
    name: &str,
    minimum: Dnp3TlsMinimum,
    ca: &str,
    chain: &str,
    key: &str,
) -> Result<Arc<PreparedTls>> {
    let directory = tempfile::Builder::new()
        .permissions(Permissions::from_mode(0o700))
        .tempdir()?;
    let material = |file: &str, pem: &str| -> Result<Dnp3TlsFile> {
        let path = directory.path().join(file);
        OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&path)?
            .write_all(pem.as_bytes())?;
        Ok(Dnp3TlsFile {
            path,
            sha256: hex::encode(Sha256::digest(pem.as_bytes())),
        })
    };
    let connection = Dnp3Connection::Tls {
        host: "127.0.0.1".into(),
        port: 20000,
        security: Dnp3TlsSecurity {
            server_name: name.to_owned(),
            ca_certificate: material("ca.pem", ca)?,
            client_certificate: material("client.pem", chain)?,
            private_key: material("client.key", key)?,
            min_tls_version: minimum,
        },
    };
    let channel = Dnp3Channel {
        id: 1,
        name: "TLS preparation".into(),
        driver_id: 1,
        collection_type: CollectionType::Report,
        report_type: ReportType::Change,
        period: None,
        status: Status::Enabled,
        connection_policy: ConnectionPolicy::default(),
        config: serde_json::from_value(serde_json::json!({
            "connection": connection, "localAddr": 1, "remoteAddr": 2
        }))?,
    };
    let resources = PreparedTls::load(Context {
        installation_root: InstallationRoot::new(directory.path(), &ByteBudget::try_new(65536)?)?,
        originals: Arc::new(engineering::Unavailable),
        channel: Arc::new(channel),
        revocations: Arc::new(revocation::Unavailable),
        deadline: Instant::now() + TIMEOUT,
        cancel: CancellationToken::new(),
    })
    .await?;
    resources
        .downcast_arc::<PreparedTls>()
        .map_err(|_| anyhow!("unexpected TLS resource"))
}

#[tokio::test]
async fn preparation_imports_matching_pkcs8_pkcs1_and_sec1_keys() -> Result<()> {
    let pki = Pki::new()?;
    pki.prepare(DNS, Tls13).await?;
    for (label, key) in [
        ("RSA PRIVATE KEY", KeyPair::generate_for(&PKCS_RSA_SHA256)?),
        ("EC PRIVATE KEY", pki.key),
    ] {
        let cert = CertificateParams::default().signed_by(&key, &pki.ca)?;
        // PKCS#8 wraps the algorithm-specific private key in its third field.
        let (_, pkcs8) = parse_der_sequence(key.serialized_der())
            .map_err(|_| anyhow!("invalid generated PKCS#8"))?;
        let der = pkcs8
            .as_sequence()?
            .get(2)
            .ok_or_else(|| anyhow!("missing private key"))?
            .as_slice()?;
        let pem = encode_string(label, LineEnding::LF, der)?;
        prepare(DNS, Tls13, &pki.ca.pem(), &cert.pem(), &pem).await?;
    }
    Ok(())
}

#[tokio::test]
async fn preparation_rejects_invalid_material_without_echoing_it() -> Result<()> {
    // PBES2 EncryptedPrivateKeyInfo for a disposable Ed25519 key. The random password was discarded.
    const ENCRYPTED_PKCS8: &str = "-----BEGIN ENCRYPTED PRIVATE KEY-----
MIGjMF8GCSqGSIb3DQEFDTBSMDEGCSqGSIb3DQEFDDAkBBDnF3tKLamd11turP5J
QUlYAgIIADAMBggqhkiG9w0CCQUAMB0GCWCGSAFlAwQBKgQQlBUdpiOTJEK4CZCA
chQM9wRASQueqgA81O1f5XVbe3SA7brSIdXtt5M2MCglxS7OHJY+ocHFNadfj50D
G5cg0QztdsUcbxwpSStl/szwZRzcVw==
-----END ENCRYPTED PRIVATE KEY-----
";

    let pki = Pki::new()?;
    let ca = pki.ca.pem();
    let chain = pki.client.pem();
    let key = pki.key.serialize_pem();
    // Even a valid matching key must be refused based on the encrypted PEM label alone.
    let encrypted = key.replace("PRIVATE KEY", "ENCRYPTED PRIVATE KEY");
    let other = KeyPair::generate()?.serialize_pem();
    let too_many = chain.repeat(65);
    let oversized = vec![0; 64 * 1024 + 1];
    let too_large = encode_string("CERTIFICATE", LineEnding::LF, &oversized)?;
    let large_key = encode_string("PRIVATE KEY", LineEnding::LF, &oversized)?;
    let mixed = format!("{key}{chain}");
    let trailing = format!("{chain}untrusted trailing data");
    let trailing_key = format!("{key}trailing data");
    let keys = key.repeat(2);
    let invalid_bundle = "invalid certificate PEM bundle";
    let invalid_key = "expected one unencrypted private key";
    let mismatch = "client certificate and private key do not match";
    let empty = "material length exceeds admission";
    let cases: &[(&str, &str, &str, &str)] = &[
        (&ca, &chain, &encrypted, invalid_key),
        (&ca, &chain, ENCRYPTED_PKCS8, invalid_key),
        (&ca, &chain, &mixed, invalid_key),
        (&ca, &chain, &keys, invalid_key),
        (&ca, &chain, &trailing_key, invalid_key),
        (&ca, &chain, &large_key, invalid_key),
        (&ca, &trailing, &key, invalid_bundle),
        (&ca, &mixed, &key, invalid_bundle),
        (&too_many, &chain, &key, invalid_bundle),
        (&ca, &too_many, &key, invalid_bundle),
        (&ca, &too_large, &key, invalid_bundle),
        (&ca, &chain, &other, mismatch),
        ("", &chain, &key, empty),
        (&ca, "", &key, empty),
    ];
    for &(roots, certs, secret, reason) in cases {
        let result = prepare(DNS, Tls13, roots, certs, secret).await;
        let error = result
            .err()
            .ok_or_else(|| anyhow!("unexpectedly admitted invalid material"))?;
        let Some(DriverError::ConfigurationError(message)) = error.downcast_ref() else {
            return Err(error);
        };
        assert_eq!(message, &format!("DNP3 TLS: {reason}"));
    }
    Ok(())
}

async fn handshake_kind(client: &TlsConnector, server: &TlsAcceptor) -> Result<HandshakeKind> {
    let (outgoing, incoming) = duplex(16384);
    let (mut client, mut server) = tokio::try_join!(
        client.connect(ServerName::try_from(DNS)?, outgoing),
        server.accept(incoming),
    )?;
    // Drive the client past the server's TLS 1.3 tickets before opening the next connection.
    server.write_all(&[1]).await?;
    assert_eq!(client.read_u8().await?, 1);
    client
        .get_ref()
        .1
        .handshake_kind()
        .ok_or_else(|| anyhow!("missing handshake kind"))
}

#[tokio::test]
async fn prepared_client_uses_explicit_aws_lc_without_compression_or_resumption() -> Result<()> {
    assert!(CryptoProvider::get_default().is_none());
    let pki = Pki::new()?;
    let prepared = pki.prepare(DNS, Tls13).await?;
    let config = &prepared.client_config;
    assert!(CryptoProvider::get_default().is_none());
    let provider = config.crypto_provider();
    let aws_lc = aws_lc_rs::default_provider();
    assert_eq!(provider.cipher_suites, aws_lc.cipher_suites);
    assert!(provider
        .kx_groups
        .iter()
        .map(|group| group.name())
        .eq(aws_lc.kx_groups.iter().map(|group| group.name())));
    assert!(config.cert_compressors.is_empty());
    assert!(config.cert_decompressors.is_empty());

    // Reuse each resolver: rustls also rejects tickets when the resolver identity changes.
    let server = TlsAcceptor::from(pki.server(Some(DNS), &TLS13, true)?);
    let mut resumable = (**config).clone();
    resumable.resumption = Resumption::in_memory_sessions(4);
    for (settings, second) in [
        (Arc::clone(config), HandshakeKind::Full),
        (Arc::new(resumable), HandshakeKind::Resumed),
    ] {
        let client = TlsConnector::from(settings);
        for expected in [HandshakeKind::Full, second] {
            assert_eq!(
                timeout(TIMEOUT, handshake_kind(&client, &server)).await??,
                expected
            );
        }
    }
    Ok(())
}

struct Outcome(Option<oneshot::Sender<ClientState>>);

impl Listener<ClientState> for Outcome {
    fn update(&mut self, state: ClientState) -> MaybeAsync<()> {
        if matches!(state, ClientState::Connected | ClientState::Shutdown) {
            if let Some(sender) = self.0.take() {
                let _ = sender.send(state);
            }
        }
        MaybeAsync::ready(())
    }
}

#[derive(Clone, Copy, Debug)]
enum Expected {
    Authenticated,
    NoCertificateRequest,
    BadCertificate,
    ProtocolVersionRejected,
}

async fn attempt(
    tls: Arc<PreparedTls>,
    server: Arc<ServerConfig>,
    expected: Expected,
    client_leaf: &Certificate,
) -> Result<()> {
    let prepared = Arc::new(Prepared::new(
        Arc::clone(&tls) as Arc<dyn Resources>,
        Arc::new(()),
    ));
    let owner = Arc::downgrade(&prepared);
    let config = tls.for_attempt(prepared);
    drop(tls);
    assert!(owner.upgrade().is_some());

    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let endpoint = EndpointList::single(listener.local_addr()?.to_string());
    let (sender, state) = oneshot::channel();
    let (mut builder, channel) =
        MasterBuilder::new(MasterChannelConfig::new(EndpointAddress::try_new(1)?));
    builder.enable();
    let task = builder.into_tls(
        LinkErrorMode::Close,
        endpoint.into_connect_handler(ConnectStrategy::default()),
        Box::new(Outcome(Some(sender))),
        config,
    );
    let mut master = OwnedMaster::spawn_task(channel, task, tracing::Span::none());
    let (socket, _) = listener.accept().await?;
    let peer = TlsAcceptor::from(server).accept(socket).await;
    let state = state.await?;
    match expected {
        Authenticated => {
            let stream = peer?;
            assert_eq!(state, ClientState::Connected);
            assert_eq!(
                stream.get_ref().1.peer_certificates(),
                Some(std::slice::from_ref(client_leaf.der()))
            );
            assert!(owner.upgrade().is_some());
            master.shutdown().await?;
            drop(stream);
        }
        NoCertificateRequest => {
            // The TLS peer succeeded, but the master must never publish Connected.
            assert!(peer?.get_ref().1.peer_certificates().is_none());
            assert_eq!(state, ClientState::Shutdown);
            master.wait_closed().await?;
        }
        BadCertificate | ProtocolVersionRejected => {
            let error = peer.err().context("server unexpectedly accepted TLS")?;
            let cause = error
                .get_ref()
                .and_then(|inner| inner.downcast_ref::<rustls::Error>());
            let expected_error = if matches!(expected, BadCertificate) {
                rustls::Error::AlertReceived(AlertDescription::BadCertificate)
            } else {
                rustls::Error::PeerIncompatible(PeerIncompatible::Tls12NotOfferedOrEnabled)
            };
            assert_eq!(
                cause,
                Some(&expected_error),
                "unexpected peer error: {error:?}"
            );
            assert_eq!(state, ClientState::Shutdown);
            master.wait_closed().await?;
        }
    }

    assert!(owner.upgrade().is_none());
    drop(master);
    Ok(())
}

#[tokio::test]
async fn native_master_requires_san_client_auth_and_version_floor() -> Result<()> {
    let pki = Pki::new()?;
    let ip = "127.0.0.1";
    for (name, san, minimum, version, expected) in [
        (DNS, Some(DNS), Tls13, &TLS13, Authenticated),
        (ip, Some(ip), Tls13, &TLS13, Authenticated),
        (DNS, Some(DNS), Tls12, &TLS12, Authenticated),
        (ip, Some(ip), Tls12, &TLS12, Authenticated),
        (DNS, Some(DNS), Tls12, &TLS13, Authenticated),
        (DNS, None, Tls13, &TLS13, BadCertificate),
        (DNS, Some(DNS), Tls13, &TLS13, NoCertificateRequest),
        (DNS, Some(DNS), Tls13, &TLS12, ProtocolVersionRejected),
    ] {
        let tls = pki.prepare(name, minimum).await?;
        let server = pki.server(san, version, !matches!(expected, NoCertificateRequest))?;
        timeout(TIMEOUT, attempt(tls, server, expected, &pki.client))
            .await?
            .with_context(|| format!("{name} SAN={san:?} {minimum:?} {version:?} {expected:?}"))?;
    }
    Ok(())
}
