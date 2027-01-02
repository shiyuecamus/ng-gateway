//! Admitted DNP3 client identity and trust material for the native master task.

use crate::types::{Dnp3Channel, Dnp3Connection, Dnp3TlsFile, Dnp3TlsMinimum, Dnp3TlsSecurity};
use dnp3::tcp::tls::TlsClientConfig;
use ng_gateway_pki::pem::{Document, Kind, Limits, Role};
use ng_gateway_sdk::{
    error::{DriverError, DriverResult},
    southward::{
        preparation::{Context, Resources},
        RuntimeChannel,
    },
};
use rustls::{
    client::{ResolvesClientCert, Resumption},
    crypto::aws_lc_rs,
    sign::{CertifiedKey, SingleCertAndKey},
    version::{TLS12, TLS13},
    ClientConfig, RootCertStore, SignatureScheme,
};
use rustls_pki_types::{CertificateDer, PrivateKeyDer, ServerName};
#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::fs::Metadata;
use std::{fmt, mem, path::Component, sync::Arc};
use tokio::task;
use zeroize::Zeroizing;

#[cfg(any(target_os = "linux", target_os = "macos"))]
use {
    nix::{fcntl::OFlag, unistd::geteuid},
    sha2::{Digest, Sha256},
    std::{
        fs::{self, OpenOptions},
        io::Read,
        os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
    },
};

const MAX_CERTIFICATE_FILE: usize = 256 * 1024;
const MAX_KEY_FILE: usize = 128 * 1024;
const MAX_DER_BLOCK: usize = 64 * 1024;
const MAX_MATERIAL_BYTES: usize = MAX_CERTIFICATE_FILE * 2 + MAX_KEY_FILE;

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
#[path = "../tests/unit/tls.rs"]
mod tests;

fn invalid(reason: &'static str) -> DriverError {
    DriverError::ConfigurationError(format!("DNP3 TLS: {reason}"))
}

fn der_buffer(length: usize) -> DriverResult<Vec<u8>> {
    let mut bytes = Vec::new();
    bytes
        .try_reserve_exact(length)
        .map_err(|_| invalid("DER allocation failed"))?;
    bytes.resize(length, 0);
    Ok(bytes)
}

fn certificates(input: &[u8]) -> DriverResult<Vec<CertificateDer<'static>>> {
    let document = Document::parse(
        input,
        Role::Certificates,
        Limits {
            encoded_bytes: MAX_CERTIFICATE_FILE,
            decoded_block_bytes: MAX_DER_BLOCK,
            decoded_total_bytes: MAX_CERTIFICATE_FILE,
            blocks: 64,
        },
    )
    .map_err(|_| invalid("invalid certificate PEM bundle"))?;
    let mut certificates = Vec::new();
    certificates
        .try_reserve_exact(document.block_count())
        .map_err(|_| invalid("certificate allocation failed"))?;
    for block in document.blocks() {
        let block = block.map_err(|_| invalid("invalid certificate block"))?;
        let mut bytes = der_buffer(block.decoded_len())?;
        block
            .decode_into(&mut bytes)
            .map_err(|_| invalid("certificate decoding failed"))?;
        certificates.push(CertificateDer::from(bytes));
    }
    Ok(certificates)
}

fn private_key(input: &[u8]) -> DriverResult<PrivateKeyDer<'static>> {
    let document = Document::parse(
        input,
        Role::PrivateKey,
        Limits {
            encoded_bytes: MAX_KEY_FILE,
            decoded_block_bytes: MAX_DER_BLOCK,
            decoded_total_bytes: MAX_DER_BLOCK,
            blocks: 1,
        },
    )
    .map_err(|_| invalid("expected one unencrypted private key"))?;
    let block = document
        .blocks()
        .next()
        .ok_or_else(|| invalid("missing private key"))?
        .map_err(|_| invalid("invalid private key block"))?;
    let kind = block.kind();
    let mut output = Zeroizing::new(der_buffer(block.decoded_len())?);
    block
        .decode_into(&mut output)
        .map_err(|_| invalid("private key decoding failed"))?;
    match kind {
        Kind::Pkcs8PrivateKey => Ok(PrivateKeyDer::Pkcs8(mem::take(&mut *output).into())),
        Kind::Pkcs1PrivateKey => Ok(PrivateKeyDer::Pkcs1(mem::take(&mut *output).into())),
        Kind::Sec1PrivateKey => Ok(PrivateKeyDer::Sec1(mem::take(&mut *output).into())),
        _ => Err(invalid("unsupported private key format")),
    }
}

impl Dnp3TlsFile {
    fn validate(&self) -> DriverResult<()> {
        if !self.path.is_absolute()
            || self.path.as_os_str().len() > 4096
            || self
                .path
                .components()
                .any(|part| matches!(part, Component::ParentDir))
            || self.sha256.len() != 64
            || !self
                .sha256
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        {
            return Err(invalid(
                "material references require absolute paths and lowercase SHA-256",
            ));
        }
        Ok(())
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn read(&self, limit: usize, private: bool) -> DriverResult<Zeroizing<Vec<u8>>> {
        let mut file = OpenOptions::new()
            .read(true)
            .custom_flags((OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK | OFlag::O_CLOEXEC).bits())
            .open(&self.path)
            .map_err(|_| invalid("material file could not be opened"))?;
        let metadata = file
            .metadata()
            .map_err(|_| invalid("material metadata could not be read"))?;
        if !metadata.is_file() {
            return Err(invalid("material must be a regular file"));
        }
        if private {
            self.require_private(&metadata)?;
        }
        let length = usize::try_from(metadata.len())
            .map_err(|_| invalid("material length exceeds admission"))?;
        if length == 0 || length > limit {
            return Err(invalid("material length exceeds admission"));
        }
        let mut bytes = Zeroizing::new(Vec::new());
        bytes
            .try_reserve_exact(length)
            .map_err(|_| invalid("material allocation failed"))?;
        bytes.resize(length, 0);
        file.read_exact(&mut bytes)
            .map_err(|_| invalid("material became unavailable during read"))?;
        let mut trailing = Zeroizing::new([0u8; 1]);
        if file
            .read(&mut *trailing)
            .map_err(|_| invalid("material changed during read"))?
            != 0
            || hex::encode(Sha256::digest(&bytes)) != self.sha256
        {
            return Err(invalid("material changed or does not match its SHA-256"));
        }
        Ok(bytes)
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn require_private(&self, opened: &Metadata) -> DriverResult<()> {
        let parent = self
            .path
            .parent()
            .ok_or_else(|| invalid("private key directory is absent"))?;
        let owner = geteuid().as_raw();
        let directory = fs::symlink_metadata(parent)
            .map_err(|_| invalid("private key directory cannot be inspected"))?;
        let key = fs::symlink_metadata(&self.path)
            .map_err(|_| invalid("private key file cannot be inspected"))?;
        if !directory.is_dir()
            || directory.uid() != owner
            || directory.permissions().mode() & 0o077 != 0
            || !key.is_file()
            || key.uid() != owner
            || key.permissions().mode() & 0o077 != 0
            || (key.dev(), key.ino()) != (opened.dev(), opened.ino())
        {
            return Err(invalid(
                "the private key and its directory must have private ownership and permissions",
            ));
        }
        #[cfg(target_os = "macos")]
        for path in [parent, self.path.as_path()] {
            if !exacl::getfacl(path, None)
                .map_err(|_| invalid("private key ACL cannot be inspected"))?
                .is_empty()
            {
                return Err(invalid("private key paths cannot carry extended ACLs"));
            }
        }
        Ok(())
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    fn read(&self, _limit: usize, _private: bool) -> DriverResult<Zeroizing<Vec<u8>>> {
        Err(invalid(
            "private-file admission is unavailable on this platform",
        ))
    }
}

impl Dnp3TlsSecurity {
    pub(super) fn validate(&self) -> DriverResult<()> {
        if !cfg!(any(target_os = "linux", target_os = "macos")) {
            return Err(invalid(
                "private-file admission is unavailable on this platform",
            ));
        }
        if self.server_name.len() > 255 || ServerName::try_from(self.server_name.as_str()).is_err()
        {
            return Err(invalid(
                "the server certificate requires an explicit DNS or IP name",
            ));
        }
        let [root, client, key] = [
            &self.ca_certificate,
            &self.client_certificate,
            &self.private_key,
        ];
        for reference in [root, client, key] {
            reference.validate()?;
        }
        if root.path == client.path || root.path == key.path || client.path == key.path {
            return Err(invalid("certificate and key roles require distinct files"));
        }
        Ok(())
    }

    fn read(&self, context: &Context) -> DriverResult<[Zeroizing<Vec<u8>>; 3]> {
        context.check()?;
        let ca = self.ca_certificate.read(MAX_CERTIFICATE_FILE, false)?;
        context.check()?;
        let certificate = self.client_certificate.read(MAX_CERTIFICATE_FILE, false)?;
        context.check()?;
        let key = self.private_key.read(MAX_KEY_FILE, true)?;
        context.check()?;
        Ok([ca, certificate, key])
    }

    fn client_config(&self, ca: &[u8], client: &[u8], key: &[u8]) -> DriverResult<ClientConfig> {
        let mut roots = RootCertStore::empty();
        for certificate in certificates(ca)? {
            roots
                .add(certificate)
                .map_err(|_| invalid("invalid CA certificate"))?;
        }
        let chain = certificates(client)?;
        let provider = Arc::new(aws_lc_rs::default_provider());
        let signing_key = provider
            .key_provider
            .load_private_key(private_key(key)?)
            .map_err(|_| invalid("private key import failed"))?;
        let certified = CertifiedKey::new(chain, signing_key);
        certified
            .keys_match()
            .map_err(|_| invalid("client certificate and private key do not match"))?;
        let versions = match self.min_tls_version {
            Dnp3TlsMinimum::Tls12 => &[&TLS12, &TLS13][..],
            Dnp3TlsMinimum::Tls13 => &[&TLS13][..],
        };
        let mut config = ClientConfig::builder_with_provider(provider)
            .with_protocol_versions(versions)
            .map_err(|_| invalid("unsupported TLS version policy"))?
            .with_root_certificates(roots)
            .with_client_cert_resolver(Arc::new(SingleCertAndKey::from(certified)));
        // Each physical attempt must witness its own client certificate request.
        config.resumption = Resumption::disabled();
        config.cert_compressors.clear();
        config.cert_decompressors.clear();
        Ok(config)
    }

    fn envelope(encoded: usize) -> usize {
        // PEM, decoded input, verification state, key import staging and one
        // bounded file sweep share the host's original material reservation.
        encoded * 4 + MAX_CERTIFICATE_FILE + 128 * 1024
    }
}

/// Immutable connection policy and its already compiled native material.
pub(super) struct PreparedTls {
    connection: Dnp3Connection,
    server_name: ServerName<'static>,
    client_config: Arc<ClientConfig>,
    retained_bytes: usize,
}

impl PreparedTls {
    /// Charge the complete bounded input envelope before the host starts a compiler.
    pub(super) fn preparation_bytes() -> usize {
        Dnp3TlsSecurity::envelope(MAX_MATERIAL_BYTES)
    }

    /// The host preparation worker owns the blocking read and crypto import until they return.
    pub(super) async fn load(context: Context) -> DriverResult<Arc<dyn Resources>> {
        let resource = task::spawn_blocking(move || {
            let channel = context
                .channel
                .downcast_ref::<Dnp3Channel>()
                .ok_or_else(|| invalid("unexpected preparation channel"))?;
            let connection = &channel.config.connection;
            let Dnp3Connection::Tls { security, .. } = connection else {
                return Err(invalid("preparation requires a TLS channel"));
            };
            security.validate()?;
            let [ca, client, key] = security.read(&context)?;
            let server_name = ServerName::try_from(security.server_name.clone())
                .map_err(|_| invalid("invalid server certificate name"))?;
            let client_config = Arc::new(security.client_config(&ca, &client, &key)?);
            context.check()?;
            Ok::<_, DriverError>(Self {
                connection: connection.clone(),
                server_name,
                client_config,
                retained_bytes: Dnp3TlsSecurity::envelope(ca.len() + client.len() + key.len()),
            })
        })
        .await
        .map_err(|_| invalid("material compiler did not complete"))??;
        Ok(Arc::new(resource))
    }

    /// Native TLS owns the original receipt until its handshake and connection retire.
    pub(super) fn for_attempt(&self, owner: Arc<dyn Send + Sync>) -> TlsClientConfig {
        let mut attempt = (*self.client_config).clone();
        // The owner includes this PreparedTls. Only the attempt may point back to it.
        attempt.client_auth_cert_resolver = Arc::new(RetainedClientCertResolver {
            delegate: attempt.client_auth_cert_resolver,
            _owner: owner,
        });
        TlsClientConfig::from_rustls_config(self.server_name.clone(), Arc::new(attempt), true)
    }
}

struct RetainedClientCertResolver {
    delegate: Arc<dyn ResolvesClientCert>,
    _owner: Arc<dyn Send + Sync>,
}

impl fmt::Debug for RetainedClientCertResolver {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RetainedClientCertResolver")
            .finish_non_exhaustive()
    }
}

impl ResolvesClientCert for RetainedClientCertResolver {
    fn resolve(&self, roots: &[&[u8]], schemes: &[SignatureScheme]) -> Option<Arc<CertifiedKey>> {
        self.delegate.resolve(roots, schemes)
    }

    fn has_certs(&self) -> bool {
        self.delegate.has_certs()
    }

    fn only_raw_public_keys(&self) -> bool {
        self.delegate.only_raw_public_keys()
    }
}

#[async_trait::async_trait]
impl Resources for PreparedTls {
    fn retained_bytes(&self) -> usize {
        self.retained_bytes
    }

    fn accepts(&self, channel: &dyn RuntimeChannel) -> bool {
        channel
            .downcast_ref::<Dnp3Channel>()
            .is_some_and(|channel| channel.config.connection == self.connection)
    }

    async fn verify(&self, context: Context) -> DriverResult<()> {
        if !self.accepts(context.channel.as_ref()) {
            return Err(invalid("prepared material is for a different connection"));
        }
        let Dnp3Connection::Tls { security, .. } = &self.connection else {
            return Err(invalid("prepared material requires a TLS channel"));
        };
        let security = security.clone();
        task::spawn_blocking(move || {
            security.read(&context)?;
            Ok(())
        })
        .await
        .map_err(|_| invalid("material verification did not complete"))?
    }
}
