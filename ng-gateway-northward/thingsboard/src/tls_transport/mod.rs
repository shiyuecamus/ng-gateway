//! Owned TLS/DNS preparation for the actual native MQTT socket extension point.

use super::{config::TransportSettings, provision::ProvisionCredentials};
use base64::{
    engine::general_purpose::{STANDARD, STANDARD_NO_PAD},
    Engine as _,
};
use bytes::Bytes;
use futures::{stream::FuturesUnordered, StreamExt};
use ng_gateway_pki::pem::{Document, Kind, Limits, Role};
use ng_gateway_plugin_runtime::budget::native_budget;
use ng_gateway_runtime::{
    admission::{
        blocking::{BlockingCompletion, BlockingJob, BlockingWork},
        native::NativeJoinScope,
        ByteBudget, ByteLease, DataLease,
    },
    allocation::{BackingOwner, Buffer, Shared},
};
use ng_gateway_sdk::{admission::ByteBudget as SdkBudget, installation::InstallationRoot};
use rumqttc::{
    tokio_rustls::{
        client::TlsStream,
        rustls::{
            crypto::aws_lc_rs::{self, sign as aws_lc_sign},
            pki_types::{CertificateDer, PrivateKeyDer, ServerName},
            sign::{CertifiedKey, SigningKey, SingleCertAndKey},
            ClientConfig, RootCertStore,
        },
        TlsConnector,
    },
    ConnectAuth, MqttOptions, NetworkOptions, Transport,
};
use sha2::{Digest, Sha256};
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
use std::{
    fs::{File, Metadata, OpenOptions},
    io::{Error as IoError, ErrorKind as StdErrorKind, Read, Result as StdResult},
    mem::size_of,
    net::{IpAddr, SocketAddr, ToSocketAddrs},
    path::{Path, PathBuf},
    pin::Pin,
    str,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    task::{Context, Poll},
    thread::Builder as ThreadBuilder,
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    net::TcpStream,
    runtime::Handle,
    sync::OnceCell,
    time,
};
use zeroize::Zeroizing;

mod trust;

#[derive(Clone, Debug)]
pub(crate) struct IdentityFiles {
    pub certificate: PathBuf,
    pub private_key: PathBuf,
}

#[derive(Clone, Debug)]
pub(crate) struct TransportInput {
    pub host: String,
    pub port: u16,
    pub settings: TransportSettings,
    pub ca_file: Option<PathBuf>,
    pub identity: Option<IdentityFiles>,
}

impl TransportInput {
    pub(crate) fn for_installation(mut self, root: &InstallationRoot) -> Self {
        if let Some(path) = self.ca_file.as_mut() {
            *path = root.resolve(&*path);
        }
        if let Some(identity) = self.identity.as_mut() {
            identity.certificate = root.resolve(&identity.certificate);
            identity.private_key = root.resolve(&identity.private_key);
        }
        self
    }
    fn validate(&self) -> StdResult<()> {
        self.settings.validate()?;
        if self
            .ca_file
            .as_ref()
            .is_some_and(|path| path.as_os_str().is_empty() || path.as_os_str().len() > 4096)
        {
            return Err(invalid("invalid MQTT CA filename"));
        }
        if !self.settings.tls && (self.ca_file.is_some() || self.settings.server_name.is_some()) {
            return Err(invalid("MQTT TLS settings require TLS"));
        }
        if self.host.is_empty() || self.host.len() > 253 || self.port == 0 {
            return Err(invalid("invalid MQTT endpoint"));
        }
        if self.identity.is_some() && !self.settings.tls {
            return Err(invalid("client certificate requires TLS"));
        }
        if let Some(identity) = &self.identity {
            if identity.certificate.is_empty() || identity.private_key.is_empty() {
                return Err(invalid("client certificate and private key are required"));
            }
        }
        Ok(())
    }
}

/// Same original fixed registry owns every preparation and resolver OS-thread join.
pub(crate) struct Preparation {
    original: SdkBudget,
    runtime: Handle,
    native: OnceCell<NativeJoinScope>,
    stopping: Arc<AtomicBool>,
}

struct CancelOnDrop(Arc<AtomicBool>);
impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

impl Preparation {
    pub(crate) fn new(original: SdkBudget) -> StdResult<Self> {
        Ok(Self {
            original,
            runtime: Handle::try_current().map_err(|_| StdErrorKind::NotConnected)?,
            native: OnceCell::new(),
            stopping: Arc::new(AtomicBool::new(false)),
        })
    }

    pub(crate) fn is_admitted_by(&self, original: &SdkBudget) -> bool {
        self.original.is_same_domain(original)
    }

    async fn run<T, F>(&self, original: ByteBudget, operation: F) -> StdResult<T>
    where
        T: Send + 'static,
        F: FnOnce(Arc<AtomicBool>, Arc<AtomicBool>) -> StdResult<T> + Send + 'static,
    {
        if self.stopping.load(Ordering::Acquire) {
            return Err(StdErrorKind::BrokenPipe.into());
        }
        let native = self
            .native
            .get_or_try_init(|| async { NativeJoinScope::new(&self.runtime, &original, 1) })
            .await?;
        if self.stopping.load(Ordering::Acquire) {
            return Err(StdErrorKind::BrokenPipe.into());
        }
        let cancel = Arc::new(AtomicBool::new(false));
        let _waiter = CancelOnDrop(Arc::clone(&cancel));
        let stop = Arc::clone(&self.stopping);
        let work_cancel = Arc::clone(&cancel);
        let (work, result) =
            BlockingWork::new(&original, move || move || operation(work_cancel, stop))?;
        let (job, completion): (BlockingJob, BlockingCompletion) = work.into();
        let done = native
            .spawn(
                ThreadBuilder::new().name("mqtt-prepare".into()),
                move || cancel.store(true, Ordering::Release),
                move || job.run_to_completion(),
            )
            .await?;
        let joined = match done.await {
            Ok(result) => result,
            Err(_) => Err(IoError::other("MQTT native preparation owner failed")),
        };
        let drained = native.drain().await;
        match joined.and(drained) {
            Ok(()) => completion.finish(),
            Err(error) => completion.reject(error),
        }
        result.await
    }

    pub(crate) async fn prepare(
        self: &Arc<Self>,
        input: TransportInput,
    ) -> StdResult<Arc<PreparedTransport>> {
        if self.stopping.load(Ordering::Acquire) {
            return Err(StdErrorKind::BrokenPipe.into());
        }
        input.validate()?;
        // Prepared material and any registered native join pay only while live.
        let original = native_budget(&self.original)?;
        let mut bytes = input.host.capacity();
        for value in [input.settings.server_name.as_ref()].into_iter().flatten() {
            bytes = bytes.checked_add(value.capacity()).ok_or_else(admission)?;
        }
        if let Some(path) = &input.ca_file {
            bytes = bytes.checked_add(path.capacity()).ok_or_else(admission)?;
        }
        if let Some(identity) = &input.identity {
            bytes = bytes
                .checked_add(identity.certificate.capacity())
                .and_then(|bytes| bytes.checked_add(identity.private_key.capacity()))
                .ok_or_else(admission)?;
        }
        let credit = original.reserve(bytes).ok_or_else(admission)?;
        let input = Shared::try_new(&original, || BackingOwner::new(input, credit))?;
        let prepared = if !input.settings.tls && input.host.parse::<IpAddr>().is_ok() {
            prepare_blocking(&original, input, &AtomicBool::new(false), &self.stopping)?
        } else {
            self.run(original.clone(), move |cancel, stop| {
                prepare_blocking(&original, input, &cancel, &stop)
            })
            .await?
        };
        if self.stopping.load(Ordering::Acquire) {
            return Err(StdErrorKind::BrokenPipe.into());
        }
        Ok(Arc::new(PreparedTransport {
            input: prepared.input,
            config: prepared.config,
            bootstrap_config: prepared.bootstrap_config,
            server_name: prepared.server_name,
            fingerprint: prepared.fingerprint,
            preparation: Arc::clone(self),
            public_identity: prepared.public_identity,
            receiving: prepared.receiving,
        }))
    }

    pub(crate) async fn drain(&self) -> StdResult<()> {
        match self.native.get() {
            Some(native) => native.drain().await,
            None => Ok(()),
        }
    }

    pub(crate) async fn shutdown(&self) -> StdResult<()> {
        self.stopping.store(true, Ordering::Release);
        match self.native.get() {
            Some(native) => native.shutdown().await,
            None => Ok(()),
        }
    }

    async fn resolve(
        &self,
        input: Shared<BackingOwner<TransportInput, ByteLease>>,
    ) -> StdResult<Resolved> {
        let original = input.retained().budget().clone();
        self.run(original.clone(), move |cancel, stop| {
            check(&cancel, &stop)?;
            let receiving = receipt(
                &original,
                256 * 1024 + input.settings.max_resolved_addresses * size_of::<SocketAddr>(),
            )?;
            let mut addresses = Vec::new();
            addresses
                .try_reserve_exact(input.settings.max_resolved_addresses)
                .map_err(|_| admission())?;
            for address in (input.host.as_str(), input.port).to_socket_addrs()? {
                check(&cancel, &stop)?;
                if addresses.contains(&address) {
                    continue;
                }
                if addresses.len() == input.settings.max_resolved_addresses {
                    return Err(invalid(
                        "MQTT resolved address count exceeds configured limit",
                    ));
                }
                addresses.push(address);
            }
            if addresses.is_empty() {
                return Err(invalid("MQTT endpoint resolved to no address"));
            }
            Ok(Resolved {
                addresses,
                _receiving: receiving,
            })
        })
        .await
    }
}

struct Resolved {
    addresses: Vec<SocketAddr>,
    _receiving: Shared<DataLease>,
}

struct PublicIdentity {
    pem: String,
    digest: [u8; 32],
}

struct Prepared {
    input: Shared<BackingOwner<TransportInput, ByteLease>>,
    config: Option<Arc<ClientConfig>>,
    bootstrap_config: Option<Arc<ClientConfig>>,
    server_name: Option<ServerName<'static>>,
    fingerprint: [u8; 32],
    public_identity: Option<PublicIdentity>,
    receiving: Shared<DataLease>,
}

/// Native TLS configuration and every returned stream retain the same original responsibility.
pub(crate) struct PreparedTransport {
    input: Shared<BackingOwner<TransportInput, ByteLease>>,
    config: Option<Arc<ClientConfig>>,
    bootstrap_config: Option<Arc<ClientConfig>>,
    server_name: Option<ServerName<'static>>,
    pub fingerprint: [u8; 32],
    preparation: Arc<Preparation>,
    public_identity: Option<PublicIdentity>,
    receiving: Shared<DataLease>,
}

/// The bootstrap exchange must never offer the device's normal client identity.
#[derive(Clone, Copy)]
pub(crate) enum TransportPurpose {
    Normal,
    Provision,
}

impl PreparedTransport {
    pub(crate) fn public_certificate(&self) -> Option<&str> {
        self.public_identity
            .as_ref()
            .map(|identity| identity.pem.as_str())
    }

    pub(crate) fn verify_certificate(&self, certificate: &str) -> StdResult<()> {
        let identity = self
            .public_identity
            .as_ref()
            .ok_or_else(|| invalid("provisioned X.509 requires local certificate and key"))?;
        if certificate.len() > self.input.settings.max_material_bytes {
            return Err(invalid("provisioned certificate exceeds material limit"));
        }
        self.receiving
            .grow(certificate.len().checked_mul(8).ok_or_else(admission)?)?;
        let digest = if certificate.contains("-----BEGIN CERTIFICATE-----") {
            let certificates = certificates(certificate.as_bytes(), &self.input.settings, 1)?;
            let certificate = certificates
                .first()
                .ok_or_else(|| invalid("invalid provisioned certificate"))?;
            Sha256::digest(certificate.as_ref())
        } else {
            let mut compact = Vec::new();
            compact
                .try_reserve_exact(certificate.len())
                .map_err(|_| admission())?;
            compact.extend(
                certificate
                    .bytes()
                    .filter(|byte| !byte.is_ascii_whitespace()),
            );
            let certificate = STANDARD
                .decode(&compact)
                .or_else(|_| STANDARD_NO_PAD.decode(&compact))
                .map_err(|_| invalid("invalid provisioned certificate"))?;
            Sha256::digest(&certificate)
        };
        if <[u8; 32]>::from(digest) != identity.digest {
            return Err(invalid(
                "provisioned certificate does not match local identity",
            ));
        }
        Ok(())
    }

    /// Admit native CONNECT authentication copies in the same original transport responsibility.
    pub(crate) fn authenticate(
        &self,
        options: &mut MqttOptions,
        credentials: &ProvisionCredentials,
    ) -> StdResult<()> {
        let (username, password) = match credentials {
            ProvisionCredentials::None => return Ok(()),
            ProvisionCredentials::AccessToken { token } => (token.as_str(), ""),
            ProvisionCredentials::MqttBasic {
                username, password, ..
            } if username.is_empty() && password.is_empty() => return Ok(()),
            ProvisionCredentials::MqttBasic {
                username, password, ..
            } => (username.as_str(), password.as_str()),
            ProvisionCredentials::X509Certificate { certificate } => {
                return self.verify_certificate(certificate)
            }
        };
        if username.is_empty()
            || username.len() > 65535
            || username.contains('\0')
            || password.len() > 65535
        {
            return Err(invalid("invalid MQTT authentication wire length"));
        }
        self.receiving.grow(
            username
                .len()
                .checked_add(password.len())
                .and_then(|bytes| bytes.checked_mul(8))
                .ok_or_else(admission)?,
        )?;
        let username = self.receiving.format(format_args!("{username}"))?;
        let mut secret = Vec::new();
        secret
            .try_reserve_exact(password.len())
            .map_err(|_| admission())?;
        secret.extend_from_slice(password.as_bytes());
        let password = Bytes::from_owner(BackingOwner::new(
            Zeroizing::new(secret),
            Shared::clone(&self.receiving),
        ));
        options.set_auth(ConnectAuth::UsernamePassword { username, password });
        Ok(())
    }

    pub(crate) fn apply(self: &Arc<Self>, options: &mut MqttOptions, purpose: TransportPurpose) {
        // The socket extension performs TLS; native TCP transport avoids a second TLS layer.
        options.set_transport(Transport::Tcp);
        let plan = Arc::clone(self);
        options.set_socket_connector(move |_logical_host, network| {
            let plan = Arc::clone(&plan);
            async move { plan.connect(network, purpose).await }
        });
    }

    async fn connect(
        self: Arc<Self>,
        network: NetworkOptions,
        purpose: TransportPurpose,
    ) -> StdResult<OwnedStream> {
        if self.preparation.stopping.load(Ordering::Acquire) {
            return Err(StdErrorKind::BrokenPipe.into());
        }
        let resolved = if let Ok(ip) = self.input.host.parse::<IpAddr>() {
            Resolved {
                addresses: vec![SocketAddr::new(ip, self.input.port)],
                _receiving: Shared::clone(&self.receiving),
            }
        } else {
            self.preparation.resolve(Shared::clone(&self.input)).await?
        };
        if self.preparation.stopping.load(Ordering::Acquire) {
            return Err(StdErrorKind::BrokenPipe.into());
        }
        let tcp = if network
            .bind_addr()
            .is_some_and(|address| address.port() != 0)
        {
            let mut last = None;
            let mut connected = None;
            for address in &resolved.addresses {
                match rumqttc_core::connect_socket_addr(*address, network.clone()).await {
                    Ok(stream) => {
                        connected = Some(stream);
                        break;
                    }
                    Err(error) => last = Some(error),
                }
            }
            connected.ok_or_else(|| last.unwrap_or_else(|| invalid("MQTT dial had no address")))?
        } else {
            // Foreground futures preserve the official100ms stagger without detached tasks.
            let mut attempts = FuturesUnordered::new();
            for (index, address) in resolved.addresses.iter().copied().enumerate() {
                let network = network.clone();
                attempts.push(async move {
                    time::sleep(Duration::from_millis(100).saturating_mul(
                        u32::try_from(index).map_err(|_| invalid("MQTT address index overflow"))?,
                    ))
                    .await;
                    rumqttc_core::connect_socket_addr(address, network).await
                });
            }
            let mut last = None;
            let stream = loop {
                match attempts.next().await {
                    Some(Ok(stream)) => break stream,
                    Some(Err(error)) => last = Some(error),
                    None => return Err(last.unwrap_or_else(|| invalid("MQTT dial had no address"))),
                }
            };
            drop(attempts);
            stream
        };
        if self.preparation.stopping.load(Ordering::Acquire) {
            return Err(StdErrorKind::BrokenPipe.into());
        }
        let config = match purpose {
            TransportPurpose::Normal => &self.config,
            TransportPurpose::Provision => &self.bootstrap_config,
        };
        let stream = if let Some(config) = config {
            let name = self
                .server_name
                .as_ref()
                .ok_or_else(|| invalid("missing verified TLS server name"))?
                .clone();
            let connector = TlsConnector::from(Arc::clone(config));
            let limit = self.input.settings.tls_buffer_bytes;
            let mut storage = Buffer::try_with_capacity(self.receiving.budget(), 1)?;
            let stream = connector
                .connect_with(name, tcp, move |connection| {
                    connection.set_buffer_limit(Some(limit))
                })
                .await?;
            storage.try_push_with(move || stream)?;
            ConnectionIo::Tls(storage)
        } else {
            ConnectionIo::Tcp(tcp)
        };
        Ok(OwnedStream {
            stream,
            _plan: self,
        })
    }
}

enum ConnectionIo {
    Tcp(TcpStream),
    Tls(Buffer<TlsStream<TcpStream>>),
}

/// Field order retires actual socket/TLS state before configuration and original work capacity.
pub(crate) struct OwnedStream {
    stream: ConnectionIo,
    _plan: Arc<PreparedTransport>,
}
impl AsyncRead for OwnedStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<StdResult<()>> {
        match &mut self.stream {
            ConnectionIo::Tcp(stream) => Pin::new(stream).poll_read(cx, buffer),
            ConnectionIo::Tls(storage) => match storage.first_mut() {
                Some(stream) => Pin::new(stream).poll_read(cx, buffer),
                None => Poll::Ready(Err(invalid("missing admitted TLS stream"))),
            },
        }
    }
}
impl AsyncWrite for OwnedStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<StdResult<usize>> {
        match &mut self.stream {
            ConnectionIo::Tcp(stream) => Pin::new(stream).poll_write(cx, bytes),
            ConnectionIo::Tls(storage) => match storage.first_mut() {
                Some(stream) => Pin::new(stream).poll_write(cx, bytes),
                None => Poll::Ready(Err(invalid("missing admitted TLS stream"))),
            },
        }
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<StdResult<()>> {
        match &mut self.stream {
            ConnectionIo::Tcp(stream) => Pin::new(stream).poll_flush(cx),
            ConnectionIo::Tls(storage) => match storage.first_mut() {
                Some(stream) => Pin::new(stream).poll_flush(cx),
                None => Poll::Ready(Err(invalid("missing admitted TLS stream"))),
            },
        }
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<StdResult<()>> {
        match &mut self.stream {
            ConnectionIo::Tcp(stream) => Pin::new(stream).poll_shutdown(cx),
            ConnectionIo::Tls(storage) => match storage.first_mut() {
                Some(stream) => Pin::new(stream).poll_shutdown(cx),
                None => Poll::Ready(Err(invalid("missing admitted TLS stream"))),
            },
        }
    }
}

fn prepare_blocking(
    original: &ByteBudget,
    input: Shared<BackingOwner<TransportInput, ByteLease>>,
    cancel: &AtomicBool,
    stop: &AtomicBool,
) -> StdResult<Prepared> {
    check(cancel, stop)?;
    let receiving = receipt(
        original,
        if input.settings.tls {
            4 * input.settings.tls_buffer_bytes + 16 * 65535 + 1024 * 1024
        } else {
            256 * 1024
        },
    )?;
    let mut digest = Sha256::new();
    let mut public_identity = None;
    let (config, bootstrap_config, server_name) = if input.settings.tls {
        let mut roots = RootCertStore::empty();
        if let Some(path) = &input.ca_file {
            let material = read_material(path, &input.settings, &receiving, cancel, stop)?;
            digest.update(&material[..]);
            for cert in certificates(&material, &input.settings, input.settings.max_certificates)? {
                roots
                    .add(cert)
                    .map_err(|_| invalid("invalid TLS trust certificate"))?;
            }
        } else {
            for cert in trust::load_platform(&input.settings, &receiving, cancel, stop)? {
                digest.update(cert.as_ref());
                roots
                    .add(cert)
                    .map_err(|_| invalid("invalid platform TLS trust certificate"))?;
            }
        }
        if roots.is_empty() {
            return Err(invalid("TLS trust store is empty"));
        }
        check(cancel, stop)?;
        let provider = Arc::new(aws_lc_rs::default_provider());
        let builder = ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(|_| invalid("TLS protocol configuration failed"))?
            .with_root_certificates(roots);
        let bootstrap_config = Arc::new(builder.clone().with_no_client_auth());
        let config = if let Some(identity) = &input.identity {
            let certificate = read_material(
                &identity.certificate,
                &input.settings,
                &receiving,
                cancel,
                stop,
            )?;
            let private_key = read_material(
                &identity.private_key,
                &input.settings,
                &receiving,
                cancel,
                stop,
            )?;
            digest.update(&certificate[..]);
            let certificates = certificates(
                &certificate,
                &input.settings,
                input.settings.max_certificates,
            )?;
            let leaf = certificates
                .first()
                .ok_or_else(|| invalid("local client certificate is empty"))?;
            let text = str::from_utf8(&certificate)
                .map_err(|_| invalid("invalid public certificate PEM"))?;
            let begin = text
                .find("-----BEGIN CERTIFICATE-----")
                .ok_or_else(|| invalid("public certificate PEM marker missing"))?;
            let end = text[begin..]
                .find("-----END CERTIFICATE-----")
                .and_then(|end| begin.checked_add(end + 25))
                .ok_or_else(|| invalid("public certificate PEM marker missing"))?;
            let pem = text
                .get(begin..end)
                .ok_or_else(|| invalid("invalid public certificate PEM bounds"))?;
            let mut owned = String::new();
            owned
                .try_reserve_exact(pem.len())
                .map_err(|_| admission())?;
            owned.push_str(pem);
            public_identity = Some(PublicIdentity {
                pem: owned,
                digest: Sha256::digest(leaf.as_ref()).into(),
            });
            let key = private_key_signer(&private_key, &input.settings)?;
            let certified = CertifiedKey::new(certificates, key);
            certified
                .keys_match()
                .map_err(|_| invalid("TLS client certificate and key are incompatible"))?;
            Arc::new(builder.with_client_cert_resolver(Arc::new(SingleCertAndKey::from(certified))))
        } else {
            Arc::clone(&bootstrap_config)
        };
        let name =
            ServerName::try_from(input.settings.server_name.as_deref().unwrap_or(&input.host))
                .map_err(|_| invalid("invalid MQTT TLS server name"))?
                .to_owned();
        (Some(config), Some(bootstrap_config), Some(name))
    } else {
        (None, None, None)
    };
    check(cancel, stop)?;
    Ok(Prepared {
        input,
        config,
        bootstrap_config,
        server_name,
        fingerprint: digest.finalize().into(),
        public_identity,
        receiving,
    })
}

fn pem_limits(settings: &TransportSettings, blocks: usize) -> Limits {
    Limits {
        encoded_bytes: settings.max_material_bytes,
        decoded_block_bytes: settings.max_material_bytes,
        decoded_total_bytes: settings.max_material_bytes,
        blocks,
    }
}

fn certificates(
    pem: &[u8],
    settings: &TransportSettings,
    limit: usize,
) -> StdResult<Vec<CertificateDer<'static>>> {
    let invalid_pem = |_| invalid("invalid TLS certificate PEM");
    let document = Document::parse(pem, Role::Certificates, pem_limits(settings, limit))
        .map_err(invalid_pem)?;
    let mut certificates = Vec::new();
    certificates
        .try_reserve_exact(document.block_count())
        .map_err(|_| admission())?;
    for block in document.blocks() {
        let block = block.map_err(invalid_pem)?;
        let length = block.decoded_len();
        let mut der = Vec::new();
        der.try_reserve_exact(length).map_err(|_| admission())?;
        der.resize(length, 0);
        block.decode_into(&mut der).map_err(invalid_pem)?;
        certificates.push(CertificateDer::from(der));
    }
    Ok(certificates)
}

fn private_key_signer(pem: &[u8], settings: &TransportSettings) -> StdResult<Arc<dyn SigningKey>> {
    let invalid_key = || invalid("invalid TLS client private key");
    let document = Document::parse(pem, Role::PrivateKey, pem_limits(settings, 1))
        .map_err(|_| invalid_key())?;
    let block = document
        .blocks()
        .next()
        .ok_or_else(invalid_key)?
        .map_err(|_| invalid_key())?;
    let kind = block.kind();
    let length = block.decoded_len();
    let mut der = Zeroizing::new(Vec::new());
    der.try_reserve_exact(length).map_err(|_| admission())?;
    der.resize(length, 0);
    let bytes = block.decode_into(&mut der).map_err(|_| invalid_key())?;
    let key = match kind {
        Kind::Pkcs1PrivateKey => PrivateKeyDer::Pkcs1(bytes.into()),
        Kind::Pkcs8PrivateKey => PrivateKeyDer::Pkcs8(bytes.into()),
        Kind::Sec1PrivateKey => PrivateKeyDer::Sec1(bytes.into()),
        _ => return Err(invalid_key()),
    };
    aws_lc_sign::any_supported_type(&key).map_err(|_| invalid_key())
}

fn read_material(
    path: &Path,
    settings: &TransportSettings,
    receiving: &DataLease,
    cancel: &AtomicBool,
    stop: &AtomicBool,
) -> StdResult<Zeroizing<Vec<u8>>> {
    check(cancel, stop)?;
    let input = open_material(path)?;
    let length = material_length(&input.metadata()?, settings.max_material_bytes)?;
    receiving.grow(length.checked_mul(16).ok_or_else(admission)?)?;
    read_material_bytes(input, length, cancel, stop)
}

/// Open the same handle that will be checked for its length and regular-file type.
fn open_material(path: &Path) -> StdResult<File> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    options.custom_flags(libc::O_NONBLOCK);
    options.open(path)
}

/// Admit a file by its opened descriptor before allocating its input buffer.
fn material_length(metadata: &Metadata, limit: usize) -> StdResult<usize> {
    if !metadata.is_file() {
        return Err(invalid("TLS material must be a regular file"));
    }
    let length =
        usize::try_from(metadata.len()).map_err(|_| invalid("TLS material length overflow"))?;
    if length == 0 || length > limit {
        return Err(invalid("TLS material exceeds configured byte limit"));
    }
    Ok(length)
}

/// Read an admitted extent, detecting unexpected EOF or growth on the same handle.
fn read_material_bytes(
    mut input: File,
    length: usize,
    cancel: &AtomicBool,
    stop: &AtomicBool,
) -> StdResult<Zeroizing<Vec<u8>>> {
    let mut bytes = Zeroizing::new(Vec::new());
    bytes.try_reserve_exact(length).map_err(|_| admission())?;
    let mut block = Zeroizing::new([0u8; 4096]);
    loop {
        check(cancel, stop)?;
        let read = input.read(&mut block[..])?;
        if read == 0 {
            break;
        }
        if bytes
            .len()
            .checked_add(read)
            .is_none_or(|size| size > length)
        {
            return Err(invalid("TLS material grew during bounded read"));
        }
        bytes.extend_from_slice(&block[..read]);
    }
    if bytes.len() != length {
        return Err(invalid("TLS material changed during bounded read"));
    }
    Ok(bytes)
}

fn receipt(original: &ByteBudget, bytes: usize) -> StdResult<Shared<DataLease>> {
    let receiving = Shared::try_new(original, || {
        DataLease::from(ByteLease::new(original.clone()))
    })?;
    receiving.grow(bytes)?;
    Ok(receiving)
}
fn check(cancel: &AtomicBool, stop: &AtomicBool) -> StdResult<()> {
    if cancel.load(Ordering::Acquire) || stop.load(Ordering::Acquire) {
        Err(StdErrorKind::Interrupted.into())
    } else {
        Ok(())
    }
}
fn invalid(reason: &'static str) -> IoError {
    IoError::new(StdErrorKind::InvalidData, reason)
}
fn admission() -> IoError {
    StdErrorKind::OutOfMemory.into()
}

#[cfg(test)]
#[path = "../../tests/unit/tls_transport.rs"]
mod tests;
