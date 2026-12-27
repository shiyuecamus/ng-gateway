//! Immutable MMS-only mTLS material, complete validation and live security obligations.

#[cfg(target_os = "macos")]
use nix::unistd;
mod revocation;
mod signature;

use crate::{
    config::{config_error, TlsConfig, TlsFile, TlsVersion, Transport},
    model::MmsChannel,
};
use base64::{engine::general_purpose, Engine};
use ng_gateway_pki::pem::{Block, Document, Kind, Limits, Role};
use ng_gateway_sdk::{
    cancellation::Cancellation,
    error::{DriverError, DriverResult},
    revocation::{Authority, Context as RevocationContext, CrlGeneration},
    southward::{
        preparation::{Context, Prepared as PreparationPrepared, Resources},
        RuntimeChannel,
    },
};

#[cfg(any(target_os = "linux", target_os = "macos"))]
use nix::fcntl::OFlag;
use rustls::{
    client::{ResolvesClientCert, Resumption, WebPkiServerVerifier},
    crypto::aws_lc_rs::{self, sign},
    pki_types::{CertificateDer, CertificateRevocationListDer, PrivateKeyDer, ServerName},
    sign::{CertifiedKey, SigningKey, SingleCertAndKey},
    version as rustls_version, ClientConfig, RootCertStore, SignatureScheme,
};
use serde::Serialize;
use sha2::{Digest, Sha256};
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::{
    collections::BTreeSet,
    future::Future,
    iter,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
#[cfg(target_os = "macos")]
use std::{
    fs::{self, Metadata},
    os::unix::fs::MetadataExt,
};
use tokio::{
    fs::OpenOptions,
    io::AsyncReadExt,
    sync::Mutex,
    task::{self as tokio_task, JoinHandle},
    time,
};
use tokio_util::sync::CancellationToken;
use x509_parser::{
    parse_x509_certificate, prelude::FromDer, revocation_list::CertificateRevocationList,
};
use zeroize::Zeroizing;

/// A 64 KiB public leaf fits the registered 90000-character base64 response contract.
const MAX_PUBLIC_CERTIFICATE_BYTES: usize = 64 * 1024;

/// A complete identity/trust generation never consults system roots or OPC UA material.
pub(super) struct Prepared {
    /// Post-compilation logical reservation, including bounded live verification staging.
    retained_bytes: usize,
    /// One immutable rustls configuration scoped to exactly these material references.
    pub(super) config: Arc<ClientConfig>,
    /// Certificate identity is independent of the IP destination.
    pub(super) server_name: ServerName<'static>,
    /// Original references, including the key; no private bytes are retained here.
    policy: TlsConfig,
    /// Earliest client/trust/CRL expiration and latest notBefore/thisUpdate.
    validity: Validity,
    /// Public leaf only; a private key can never enter a capability response.
    pub(super) public_certificate: CertificateDer<'static>,
    /// Authenticated complete issuer/scope facts, compared against the host's durable floor.
    pub(super) generations: Vec<CrlGeneration>,
    /// At most one complete file sweep; cancellation never detaches its IO completion.
    checks: Mutex<Work<()>>,
    /// Connector shutdown seals further material operations before joining them.
    stopping: AtomicBool,
}

/// Construction performs no IO; the connector retains bootstrap across lost callers.
pub(super) struct Material {
    /// Host reservation follows the compiled material through connector retirement.
    _reservation: Option<PreparationPrepared>,
    /// The actual host journals authenticated knowledge before any network association.
    authority: Arc<dyn Authority>,
    /// Complete immutable policy and per-operation byte/count/absolute-time budgets.
    policy: TlsConfig,
    /// One bootstrap task and its terminal, reusable result.
    bootstrap: Mutex<Work<Arc<Prepared>>>,
    /// No new bootstrap can begin after connector retirement.
    stopping: AtomicBool,
}

/// A single admitted task retains its handle, original deadline and terminal failure.
struct Work<T> {
    /// Never aborted or removed until real completion is observed.
    task: Option<JoinHandle<DriverResult<T>>>,
    /// An operation's absolute bound survives cancellation of its waiting caller.
    deadline: Option<Instant>,
    /// Bootstrap success is reusable; failed sweeps remain failed until replacement.
    result: Option<Result<T, String>>,
}

impl<T> Default for Work<T> {
    fn default() -> Self {
        Self {
            task: None,
            deadline: None,
            result: None,
        }
    }
}

impl<T: Clone + Send + 'static> Work<T> {
    /// One task per owner bounds concurrent filesystem work and retained input memory.
    async fn wait<F: Future<Output = DriverResult<T>> + Send + 'static>(
        &mut self,
        operation: impl FnOnce(Instant) -> F,
        timeout: Duration,
        cancel: &Cancellation,
        caller_deadline: Instant,
    ) -> DriverResult<T> {
        if cancel.is_cancelled() {
            return Err(DriverError::ServiceUnavailable);
        }
        if Instant::now() >= caller_deadline {
            return Err(DriverError::Timeout(Duration::ZERO));
        }
        if let Some(result) = &self.result {
            return result.clone().map_err(config_error);
        }
        if self.task.is_none() {
            let deadline = Instant::now()
                .checked_add(timeout)
                .ok_or_else(|| config_error("TLS material deadline overflow"))?
                .min(caller_deadline);
            self.deadline = Some(deadline);
            self.task = Some(tokio::spawn(operation(deadline)));
        }
        let deadline = self
            .deadline
            .ok_or_else(|| config_error("TLS material task lacks its deadline"))?;
        let task = self
            .task
            .as_mut()
            .ok_or_else(|| config_error("TLS material task is absent"))?;
        let result = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(DriverError::ServiceUnavailable),
            _ = time::sleep_until(deadline.into()) => {
                self.result = Some(Err("TLS material operation exceeded its original deadline".into()));
                return Err(config_error("TLS material operation exceeded its original deadline"));
            }
            _ = time::sleep_until(caller_deadline.into()) => return Err(DriverError::Timeout(Duration::ZERO)),
            result = task => result,
        };
        self.task = None;
        self.result = Some(
            result
                .map_err(|cause| format!("TLS material owner failed: {cause}"))
                .and_then(|result| result.map_err(|cause| cause.to_string())),
        );
        self.result
            .as_ref()
            .ok_or_else(|| config_error("TLS material result is absent"))?
            .clone()
            .map_err(config_error)
    }

    /// A timed-out shutdown retains this exact handle; another call may finish its join.
    async fn shutdown(&mut self, timeout: Duration) -> DriverResult<()> {
        if let Some(task) = &mut self.task {
            let result = time::timeout(timeout, task).await.map_err(|_| {
                DriverError::ShutdownIncomplete {
                    reason: "MMS TLS material IO has not confirmed completion".into(),
                }
            })?;
            self.task = None;
            self.result = Some(
                result
                    .map_err(|cause| format!("TLS material owner failed: {cause}"))
                    .and_then(|result| result.map_err(|cause| cause.to_string())),
            );
        }
        Ok(())
    }
}

impl Material {
    /// Pure construction prevents a cancelled factory from orphaning filesystem tasks.
    pub(super) fn new(policy: &TlsConfig, authority: Arc<dyn Authority>) -> Self {
        Self {
            _reservation: None,
            authority,
            policy: policy.clone(),
            bootstrap: Mutex::new(Work::default()),
            stopping: AtomicBool::new(false),
        }
    }

    /// Production construction requires the exact compiled resources admitted by the host.
    pub(super) fn from_prepared(
        value: PreparationPrepared,
        channel: &MmsChannel,
        authority: Arc<dyn Authority>,
    ) -> DriverResult<Self> {
        if !value.resources().accepts(channel) {
            return Err(config_error(
                "compiled TLS material does not match the channel policy",
            ));
        }
        let prepared = Arc::clone(value.resources())
            .downcast_arc::<Prepared>()
            .map_err(|_| config_error("compiled MMS TLS resource type is invalid"))?;
        Ok(Self {
            _reservation: Some(value),
            authority,
            policy: prepared.policy.clone(),
            bootstrap: Mutex::new(Work {
                task: None,
                deadline: None,
                result: Some(Ok(prepared)),
            }),
            stopping: AtomicBool::new(false),
        })
    }

    /// Borrow the installed authority for this actual runtime association.
    pub(super) fn revocations(&self) -> &Arc<dyn Authority> {
        &self.authority
    }
    /// Inspect the compiled public generation without publishing revocation knowledge.
    pub(super) async fn inspect(
        &self,
        cancel: &Cancellation,
        deadline: Instant,
    ) -> DriverResult<Arc<Prepared>> {
        let mut work = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(DriverError::ServiceUnavailable),
            _ = time::sleep_until(deadline.into()) => return Err(DriverError::Timeout(Duration::ZERO)),
            work = self.bootstrap.lock() => work,
        };
        if self.stopping.load(Ordering::Acquire) {
            return Err(DriverError::ServiceUnavailable);
        }
        let policy = self.policy.clone();
        let authority = Arc::clone(&self.authority);
        let prepared = work
            .wait(
                |deadline| async move { Prepared::load(&policy, authority, deadline).await },
                Duration::from_millis(self.policy.material_timeout_ms),
                cancel,
                deadline,
            )
            .await?;
        drop(work);
        Ok(prepared)
    }

    /// A connection must verify originals and publish signed knowledge before opening TCP.
    pub(super) async fn prepare(
        &self,
        cancel: &CancellationToken,
        deadline: Instant,
    ) -> DriverResult<Arc<Prepared>> {
        let observation = Cancellation::from(cancel);
        let prepared = self.inspect(&observation, deadline).await?;
        let security = Security {
            prepared: Arc::clone(&prepared),
            validity: prepared.validity,
            purpose: Purpose::Installed,
            authority: Arc::clone(&self.authority),
        };
        security.check(cancel, deadline).await?;
        Ok(prepared)
    }

    /// Join bootstrap and every live sweep before native connector retirement succeeds.
    pub(super) async fn shutdown(&self) -> DriverResult<()> {
        self.stopping.store(true, Ordering::Release);
        let timeout = Duration::from_millis(self.policy.material_timeout_ms);
        let mut work = self.bootstrap.lock().await;
        work.shutdown(timeout).await?;
        if let Some(Ok(prepared)) = &work.result {
            prepared.stopping.store(true, Ordering::Release);
            prepared.checks.lock().await.shutdown(timeout).await?;
        }
        Ok(())
    }
}

/// Only installed acquisition may advance the durable anti-rollback floor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Purpose {
    Installed,
    Isolated,
}

/// Every active connection additionally owns its original complete peer chain bounds.
pub(super) struct Security {
    /// Shared immutable material and cryptographic configuration.
    prepared: Arc<Prepared>,
    purpose: Purpose,
    /// Actual authenticated peer validity, never a configured or inferred hostname assertion.
    validity: Validity,
    /// Durable admission is supplied by the installed runtime, after compilation.
    authority: Arc<dyn Authority>,
}

/// One handshake's actual client-certificate selection; another attempt cannot satisfy it.
#[derive(Debug)]
pub(super) struct MutualAuth {
    /// Vetted rustls resolver owns signing behavior and the exact configured identity.
    delegate: Arc<dyn ResolvesClientCert>,
    /// Set only when a real CertificateRequest selected an admissible identity.
    selected: AtomicBool,
}

impl ResolvesClientCert for MutualAuth {
    fn resolve(&self, hints: &[&[u8]], schemes: &[SignatureScheme]) -> Option<Arc<CertifiedKey>> {
        let identity = self.delegate.resolve(hints, schemes);
        if identity.is_some() {
            self.selected.store(true, Ordering::Release);
        }
        identity
    }
    fn has_certs(&self) -> bool {
        self.delegate.has_certs()
    }
}

impl MutualAuth {
    /// Successful server authentication cannot stand in for actual mutual authentication.
    pub(super) fn require_selected(&self) -> DriverResult<()> {
        if !self.selected.load(Ordering::Acquire) {
            return Err(config_error(
                "MMS TLS server did not request the configured client identity",
            ));
        }
        Ok(())
    }
}

/// Absolute wall-time certificate boundaries are rechecked throughout the live association.
#[derive(Clone, Copy)]
struct Validity {
    /// Greatest lower validity bound across all required immutable objects.
    starts: i64,
    /// Smallest exclusive expiry across certificates and required CRLs.
    expires: i64,
}

/// Public connector identity; no file paths or private material can enter the response.
#[derive(Serialize)]
#[serde(tag = "mode", rename_all = "camelCase")]
pub(super) enum Identity<'a> {
    /// Explicit unencrypted mode has no claimed certificate identity.
    Tcp,
    /// The exact loaded certificate and independent immutable trust generation.
    Tls {
        /// Public leaf DER; keys are absent from this type.
        client_certificate_der_base64: String,
        /// Public leaf fingerprint, distinct from source-file fingerprints.
        client_certificate_sha256: String,
        /// Actual configured DNS/IP certificate identity.
        server_name: &'a str,
        /// Original complete trust files, scoped to this MMS channel only.
        trust_material_sha256: Vec<&'a str>,
        /// Original complete CRL files, distinct from trust anchors.
        revocation_material_sha256: Vec<&'a str>,
        /// Pinned signing-authority originals do not become TLS server trust anchors.
        revocation_issuer_material_sha256: Vec<&'a str>,
        /// Greatest lower validity bound is represented without JS integer loss.
        not_before_unix: String,
        /// Exclusive upper validity bound across immutable local material.
        not_after_unix: String,
        /// Maximum active material-check interval.
        material_check_interval_ms: u64,
    },
}

impl Default for Validity {
    fn default() -> Self {
        Self {
            starts: i64::MIN,
            expires: i64::MAX,
        }
    }
}

impl Validity {
    /// Preserve complete DER and intersect validity for every required certificate.
    fn include_certificate(&mut self, certificate: &CertificateDer<'_>) -> DriverResult<()> {
        let (remaining, parsed) = parse_x509_certificate(certificate.as_ref())
            .map_err(|_| config_error("TLS certificate DER is invalid"))?;
        signature::validate(
            &parsed.tbs_certificate.signature,
            &parsed.signature_algorithm,
        )?;
        signature::validate_key(parsed.public_key())?;
        if !remaining.is_empty() {
            return Err(config_error("TLS certificate has trailing DER content"));
        }
        self.include(
            parsed.validity().not_before.timestamp(),
            parsed.validity().not_after.timestamp(),
        )
    }

    /// Intersect evidence instead of extending one object's lifetime from another.
    fn include(&mut self, starts: i64, expires: i64) -> DriverResult<()> {
        if starts >= expires {
            return Err(config_error("TLS material validity interval is empty"));
        }
        self.starts = self.starts.max(starts);
        self.expires = self.expires.min(expires);
        self.check()
    }

    /// A clock outside the supported epoch cannot preserve an authenticated association.
    fn check(self) -> DriverResult<()> {
        let now = current_seconds()?;
        if now < self.starts || now >= self.expires {
            return Err(config_error(
                "MMS TLS certificate or CRL is not currently valid",
            ));
        }
        Ok(())
    }
}

/// Convert the real clock with checked range handling, independently of MMS source time.
fn current_seconds() -> DriverResult<i64> {
    i64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|_| config_error("TLS system clock precedes the Unix epoch"))?
            .as_secs(),
    )
    .map_err(|_| config_error("TLS system clock exceeds the supported range"))
}

#[async_trait::async_trait]
impl Resources for Prepared {
    fn retained_bytes(&self) -> usize {
        self.retained_bytes
    }
    fn accepts(&self, channel: &dyn RuntimeChannel) -> bool {
        channel.downcast_ref::<MmsChannel>().is_some_and(|channel| {
            matches!(&channel.config.transport, Transport::Tls { security, .. } if security.as_ref() == &self.policy)
        })
    }
    async fn verify(&self, context: Context) -> DriverResult<()> {
        context.check()?;
        if !self.accepts(context.channel.as_ref()) {
            return Err(config_error(
                "compiled TLS material does not match the channel policy",
            ));
        }
        self.validity.check()?;
        // This future is retained by the admitted host operation; a dropped HTTP
        // observer cannot detach either the file reads or their OS completion.
        self.check_files().await?;
        context.revocations.check(&self.generations)?;
        self.validity.check()?;
        context.check()
    }
}

impl Prepared {
    /// Encode only the public, original identity and immutable realm fingerprints.
    pub(super) fn identity(&self) -> Identity<'_> {
        Identity::Tls {
            client_certificate_der_base64: general_purpose::STANDARD
                .encode(self.public_certificate.as_ref()),
            client_certificate_sha256: hex::encode(Sha256::digest(
                self.public_certificate.as_ref(),
            )),
            server_name: &self.policy.server_name,
            trust_material_sha256: self
                .policy
                .trust_anchors
                .iter()
                .map(|source| source.sha256.as_str())
                .collect(),
            revocation_material_sha256: self
                .policy
                .revocation_lists
                .iter()
                .map(|source| source.sha256.as_str())
                .collect(),
            revocation_issuer_material_sha256: self
                .policy
                .revocation_issuers
                .iter()
                .map(|source| source.sha256.as_str())
                .collect(),
            not_before_unix: self.validity.starts.to_string(),
            not_after_unix: self.validity.expires.to_string(),
            material_check_interval_ms: self.policy.material_check_interval_ms,
        }
    }
    /// Scope client-auth evidence and resumption to one concrete connection attempt.
    pub(super) fn attempt(&self) -> (Arc<ClientConfig>, Arc<MutualAuth>) {
        let mut config = self.config.as_ref().clone();
        let authentication = Arc::new(MutualAuth {
            delegate: Arc::clone(&config.client_auth_cert_resolver),
            selected: AtomicBool::new(false),
        });
        config.client_auth_cert_resolver =
            Arc::clone(&authentication) as Arc<dyn ResolvesClientCert>;
        (Arc::new(config), authentication)
    }
    /// Read every exact file under one byte/count allowance, then build strict mutual TLS.
    pub(super) async fn load(
        policy: &TlsConfig,
        authority: Arc<dyn Authority>,
        caller_deadline: Instant,
    ) -> DriverResult<Arc<Self>> {
        check_deadline(caller_deadline)?;
        policy.validate()?;
        let deadline = Instant::now()
            .checked_add(Duration::from_millis(policy.material_timeout_ms))
            .ok_or_else(|| config_error("TLS material deadline overflow"))?
            .min(caller_deadline);
        let mut bytes = 0usize;
        let mut inputs = Vec::new();
        // Input count is bounded by policy validation; the host reserves the complete
        // encoded/DER/compiler envelope before polling this native future.
        for (source, private) in iter::once((&policy.client_certificate, false))
            .chain(iter::once((&policy.private_key, true)))
            .chain(policy.trust_anchors.iter().map(|source| (source, false)))
            .chain(
                policy
                    .revocation_issuers
                    .iter()
                    .map(|source| (source, false)),
            )
            .chain(policy.revocation_lists.iter().map(|source| (source, false)))
        {
            inputs.push(read(source, policy, &mut bytes, private).await?);
            check_deadline(deadline)?;
        }
        let retained_bytes = policy.material_envelope_bytes(bytes)?;
        let policy = policy.clone();
        // ASN.1 parsing and signature verification never occupy an async worker. The
        // preparation owner keeps count/bytes and joins this exact blocking task.
        tokio_task::spawn_blocking(move || {
            Self::compile(&policy, inputs, authority, deadline, retained_bytes)
        })
        .await
        .map_err(|cause| config_error(format!("TLS material compiler failed: {cause}")))?
    }

    /// Pure compilation consumes exact original bytes; no paths are reopened here.
    fn compile(
        policy: &TlsConfig,
        inputs: Vec<Zeroizing<Vec<u8>>>,
        authority: Arc<dyn Authority>,
        deadline: Instant,
        retained_bytes: usize,
    ) -> DriverResult<Arc<Self>> {
        let mut inputs = inputs.into_iter();
        let chain_input = inputs
            .next()
            .ok_or_else(|| config_error("TLS compiler client certificate is absent"))?;
        let key_input = inputs
            .next()
            .ok_or_else(|| config_error("TLS compiler private key is absent"))?;
        let mut certificates = 0usize;
        let chain = parse_certificates(&chain_input, policy, &mut certificates)?;
        let leaf = chain
            .first()
            .ok_or_else(|| config_error("MMS client certificate chain is empty"))?;
        if leaf.len() > MAX_PUBLIC_CERTIFICATE_BYTES {
            return Err(config_error(
                "MMS client leaf exceeds public-identity response admission",
            ));
        }
        let (remaining, parsed) = parse_x509_certificate(leaf.as_ref())
            .map_err(|_| config_error("MMS client leaf certificate is invalid"))?;
        if !remaining.is_empty() || parsed.is_ca() {
            return Err(config_error(
                "MMS client identity must be one end-entity certificate",
            ));
        }
        let usage = parsed
            .extended_key_usage()
            .map_err(|_| config_error("MMS client certificate has invalid extended key usage"))?
            .ok_or_else(|| {
                config_error("MMS client certificate requires explicit clientAuth usage")
            })?;
        if !usage.value.client_auth {
            return Err(config_error(
                "MMS client certificate does not permit clientAuth",
            ));
        }
        let mut validity = Validity::default();
        for certificate in &chain {
            validity.include_certificate(certificate)?;
        }
        validate_local_chain(&chain, deadline)?;
        let public_certificate = leaf.clone();
        let key = compile_signing_key(&key_input, policy)?;
        let mut roots = RootCertStore::empty();
        for _ in &policy.trust_anchors {
            let input = inputs
                .next()
                .ok_or_else(|| config_error("TLS compiler trust original is absent"))?;
            for certificate in parse_certificates(&input, policy, &mut certificates)? {
                validity.include_certificate(&certificate)?;
                let (_, parsed) = parse_x509_certificate(certificate.as_ref())
                    .map_err(|_| config_error("TLS trust anchor is invalid"))?;
                if !parsed.is_ca() {
                    return Err(config_error(
                        "TLS trust anchors must be explicit CA certificates",
                    ));
                }
                roots
                    .add(certificate)
                    .map_err(|_| config_error("TLS trust anchor cannot be admitted"))?;
            }
        }
        let mut crls = Vec::new();
        let mut issuers = Vec::new();
        for _ in &policy.revocation_issuers {
            let input = inputs
                .next()
                .ok_or_else(|| config_error("TLS compiler issuer original is absent"))?;
            for certificate in parse_certificates(&input, policy, &mut certificates)? {
                validity.include_certificate(&certificate)?;
                issuers.push(certificate);
            }
        }
        let mut generations = Vec::new();
        for _ in &policy.revocation_lists {
            let input = inputs
                .next()
                .ok_or_else(|| config_error("TLS compiler CRL original is absent"))?;
            let document = Document::parse(
                &input,
                Role::RevocationLists,
                pem_limits(
                    policy,
                    policy
                        .limits
                        .max_revocation_lists
                        .saturating_sub(crls.len()),
                ),
            )
            .map_err(|_| {
                config_error("TLS CRL document exceeds its complete role or byte admission")
            })?;
            for block in document.blocks() {
                let crl =
                    decode_public(block.map_err(|_| config_error("TLS CRL framing is invalid"))?)?;
                if crls.len() >= policy.limits.max_revocation_lists {
                    return Err(config_error("TLS CRL count exceeds its admission"));
                }
                let (remaining, parsed) = CertificateRevocationList::from_der(&crl)
                    .map_err(|_| config_error("TLS CRL DER is invalid"))?;
                if !remaining.is_empty() {
                    return Err(config_error("TLS CRL has trailing DER content"));
                }
                let next = parsed
                    .next_update()
                    .ok_or_else(|| config_error("TLS CRL requires nextUpdate"))?;
                validity.include(parsed.last_update().timestamp(), next.timestamp())?;
                let generation = revocation::authenticate(&parsed, &crl, &issuers, deadline)?;
                reject_revoked_local_chain(&chain, &parsed, &issuers, deadline)?;
                if generations
                    .iter()
                    .any(|previous: &CrlGeneration| previous.scope == generation.scope)
                {
                    return Err(config_error("complete CRL policy repeats an issuer scope"));
                }
                generations.push(generation);
                crls.push(CertificateRevocationListDer::from(crl));
            }
        }
        if inputs.next().is_some() {
            return Err(config_error("TLS compiler has unbound originals"));
        }
        if crls.is_empty() {
            return Err(config_error(
                "TLS requires nonempty complete revocation material",
            ));
        }
        let provider = Arc::new(aws_lc_rs::default_provider());
        let verifier =
            WebPkiServerVerifier::builder_with_provider(Arc::new(roots), Arc::clone(&provider))
                .with_crls(crls)
                .enforce_revocation_expiration()
                .build()
                .map_err(|_| config_error("TLS trust or revocation configuration is invalid"))?;
        let versions = policy
            .versions
            .iter()
            .map(|version| match version {
                TlsVersion::Tls12 => &rustls_version::TLS12,
                TlsVersion::Tls13 => &rustls_version::TLS13,
            })
            .collect::<Vec<_>>();
        let certified = CertifiedKey::new(chain, key);
        certified
            .keys_match()
            .map_err(|_| config_error("MMS client private key and certificate do not match"))?;
        let mut config = ClientConfig::builder_with_provider(provider)
            .with_protocol_versions(&versions)
            .map_err(|_| config_error("TLS versions are unsupported by the selected provider"))?
            .with_webpki_verifier(verifier)
            .with_client_cert_resolver(Arc::new(SingleCertAndKey::from(certified)));
        config.resumption = Resumption::disabled();
        config.enable_early_data = false;
        config.enable_secret_extraction = false;
        config.cert_decompressors.clear();
        config.cert_compressors.clear();
        let server_name = ServerName::try_from(policy.server_name.clone())
            .map_err(|_| config_error("TLS server certificate name is invalid"))?;
        check_deadline(deadline)?;
        authority.check(&generations)?;
        Ok(Arc::new(Self {
            retained_bytes,
            config: Arc::new(config),
            server_name,
            policy: policy.clone(),
            validity,
            public_certificate,
            generations,
            checks: Mutex::new(Work::default()),
            stopping: AtomicBool::new(false),
        }))
    }

    /// Recheck exact originals and permissions; changed material requires a new topology revision.
    async fn check_files(&self) -> DriverResult<()> {
        let mut bytes = 0usize;
        for (source, private) in iter::once((&self.policy.client_certificate, false))
            .chain(iter::once((&self.policy.private_key, true)))
            .chain(
                self.policy
                    .trust_anchors
                    .iter()
                    .map(|source| (source, false)),
            )
            .chain(
                self.policy
                    .revocation_lists
                    .iter()
                    .map(|source| (source, false)),
            )
            .chain(
                self.policy
                    .revocation_issuers
                    .iter()
                    .map(|source| (source, false)),
            )
        {
            let _ = read(source, &self.policy, &mut bytes, private).await?;
        }
        self.validity.check()
    }

    /// Bind only the certificates actually authenticated by this TLS connection.
    pub(super) fn peer(
        self: &Arc<Self>,
        chain: &[CertificateDer<'_>],
        authority: &Arc<dyn Authority>,
        purpose: Purpose,
    ) -> DriverResult<Arc<Security>> {
        if chain.is_empty() || chain.len() > self.policy.limits.max_certificates {
            return Err(config_error(
                "TLS authenticated peer chain is absent or exceeds admission",
            ));
        }
        let mut validity = self.validity;
        for certificate in chain {
            validity.include_certificate(certificate)?;
        }
        Ok(Arc::new(Security {
            purpose,
            prepared: Arc::clone(self),
            validity,
            authority: Arc::clone(authority),
        }))
    }
}

impl Security {
    /// No application IO can proceed after a known certificate/CRL time boundary.
    pub(super) fn check_time(&self) -> DriverResult<()> {
        self.validity.check()
    }

    /// The session owner checks material on its own bounded timer, including idle associations.
    pub(super) async fn check(
        &self,
        cancel: &CancellationToken,
        deadline: Instant,
    ) -> DriverResult<()> {
        self.check_time()?;
        let mut work = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(DriverError::ServiceUnavailable),
            _ = time::sleep_until(deadline.into()) => return Err(DriverError::Timeout(Duration::ZERO)),
            work = self.prepared.checks.lock() => work,
        };
        if self.prepared.stopping.load(Ordering::Acquire) {
            return Err(DriverError::ServiceUnavailable);
        }
        let prepared = Arc::clone(&self.prepared);
        let authority = Arc::clone(&self.authority);
        let purpose = self.purpose;
        let timeout = Duration::from_millis(prepared.policy.material_timeout_ms);
        work.wait(
            |deadline| async move {
                prepared.check_files().await?;
                if purpose == Purpose::Isolated {
                    return authority.check(&prepared.generations);
                }
                authority
                    .admit(
                        prepared.generations.clone(),
                        RevocationContext {
                            deadline,
                            cancel: CancellationToken::new(),
                        },
                    )
                    .await
            },
            timeout,
            &Cancellation::from(cancel),
            deadline,
        )
        .await?;
        work.result = None;
        work.deadline = None;
        self.check_time()
    }

    /// Maximum interval before an out-of-band material change is fenced by its owner.
    pub(super) fn check_interval(&self) -> Duration {
        Duration::from_millis(self.prepared.policy.material_check_interval_ms)
    }

    /// Each material operation is independently bounded without expanding a caller deadline.
    pub(super) fn operation_timeout(&self) -> Duration {
        Duration::from_millis(self.prepared.policy.material_timeout_ms)
    }
}

/// Bounded original bytes are hashed after reading and before PEM/ASN.1 construction.
async fn read(
    source: &TlsFile,
    policy: &TlsConfig,
    used: &mut usize,
    private: bool,
) -> DriverResult<Zeroizing<Vec<u8>>> {
    #[cfg(not(unix))]
    if private {
        return Err(config_error(
            "MMS TLS private-file ACL admission is unavailable on this platform",
        ));
    }
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    options.custom_flags((OFlag::O_NONBLOCK | OFlag::O_NOFOLLOW).bits());
    let file = options
        .open(&source.path)
        .await
        .map_err(|_| config_error("referenced TLS material is unavailable"))?;
    let metadata = file
        .metadata()
        .await
        .map_err(|_| config_error("TLS material metadata is unavailable"))?;
    if !metadata.is_file() {
        return Err(config_error("TLS material must be a regular file"));
    }
    #[cfg(unix)]
    if private && metadata.permissions().mode() & 0o077 != 0 {
        return Err(config_error(
            "TLS private key permits group or other access",
        ));
    }
    #[cfg(target_os = "macos")]
    if private {
        private_acl(source, &metadata).await?;
    }
    let size = usize::try_from(metadata.len())
        .map_err(|_| config_error("TLS material length exceeds addressable memory"))?;
    let allowance = policy
        .limits
        .max_file_bytes
        .min(policy.limits.max_material_bytes.saturating_sub(*used));
    if size == 0 || size > allowance {
        return Err(config_error("TLS material exceeds complete byte admission"));
    }
    let mut bytes = Zeroizing::new(Vec::new());
    bytes
        .try_reserve_exact(size + 1)
        .map_err(|_| config_error("TLS material allocation failed"))?;
    bytes.resize(size + 1, 0);
    let mut offset = 0usize;
    let mut file = file;
    while offset < bytes.len() {
        let count = file
            .read(&mut bytes[offset..])
            .await
            .map_err(|_| config_error("TLS material cannot be read"))?;
        if count == 0 {
            break;
        }
        offset = offset
            .checked_add(count)
            .ok_or_else(|| config_error("TLS read offset overflow"))?;
    }
    if offset != size {
        return Err(config_error(
            "TLS original bytes changed or exceed their pinned admission",
        ));
    }
    bytes.truncate(size);
    if hex::encode(Sha256::digest(&bytes)) != source.sha256 {
        return Err(config_error(
            "TLS original bytes changed or exceed their pinned admission",
        ));
    }
    *used = used
        .checked_add(bytes.len())
        .ok_or_else(|| config_error("TLS material byte admission overflow"))?;
    Ok(bytes)
}

/// Darwin keys require an owned private directory and no extended ACLs on either object.
/// The protected directory prevents another principal from substituting a path during ACL
/// admission. Its original file identity must match the already-open regular descriptor.
#[cfg(target_os = "macos")]
async fn private_acl(source: &TlsFile, opened: &Metadata) -> DriverResult<()> {
    let path = source.path.clone();
    let identity = (opened.dev(), opened.ino());
    // One bounded ACL adapter per sequential material task. The complete material owner
    // retains this join through cancellation; native ACL count is capped by Darwin itself.
    tokio_task::spawn_blocking(move || {
        let parent = path
            .parent()
            .ok_or_else(|| config_error("TLS key private directory is absent"))?;
        let directory = fs::symlink_metadata(parent)
            .map_err(|_| config_error("TLS key private directory cannot be inspected"))?;
        let owner = unistd::geteuid().as_raw();
        if !directory.is_dir()
            || directory.uid() != owner
            || directory.permissions().mode() & 0o077 != 0
            || !exacl::getfacl(parent, None)
                .map_err(|_| config_error("TLS key directory ACL cannot be inspected"))?
                .is_empty()
        {
            return Err(config_error(
                "MMS TLS key requires an owned private directory without extended ACLs",
            ));
        }
        let metadata = fs::symlink_metadata(&path)
            .map_err(|_| config_error("TLS private file identity cannot be inspected"))?;
        if !metadata.is_file()
            || (metadata.dev(), metadata.ino()) != identity
            || metadata.uid() != owner
            || metadata.permissions().mode() & 0o077 != 0
            || !exacl::getfacl(&path, None)
                .map_err(|_| config_error("TLS private file ACL cannot be inspected"))?
                .is_empty()
        {
            return Err(config_error(
                "MMS TLS private file identity or extended ACL is inadmissible",
            ));
        }
        Ok(())
    })
    .await
    .map_err(|_| config_error("TLS private-file ACL owner failed"))?
}

/// Count/length admission is complete before any DER destination is allocated.
fn pem_limits(policy: &TlsConfig, blocks: usize) -> Limits {
    Limits {
        encoded_bytes: policy.limits.max_file_bytes,
        decoded_block_bytes: policy.limits.max_file_bytes,
        decoded_total_bytes: policy.limits.max_material_bytes,
        blocks,
    }
}

fn decode_public(block: Block<'_>) -> DriverResult<Vec<u8>> {
    let mut output = Vec::new();
    output
        .try_reserve_exact(block.decoded_len())
        .map_err(|_| config_error("TLS DER allocation failed"))?;
    output.resize(block.decoded_len(), 0);
    block
        .decode_into(&mut output)
        .map_err(|_| config_error("TLS PEM encoding is invalid"))?;
    Ok(output)
}

/// Public certificates preserve exact DER octets and the original complete count bound.
fn parse_certificates(
    input: &[u8],
    policy: &TlsConfig,
    count: &mut usize,
) -> DriverResult<Vec<CertificateDer<'static>>> {
    let document = Document::parse(
        input,
        Role::Certificates,
        pem_limits(
            policy,
            policy.limits.max_certificates.saturating_sub(*count),
        ),
    )
    .map_err(|_| {
        config_error("TLS certificate document exceeds its complete role or byte admission")
    })?;
    let mut certificates = Vec::new();
    certificates
        .try_reserve_exact(document.block_count())
        .map_err(|_| config_error("TLS certificate table allocation failed"))?;
    for block in document.blocks() {
        let block = block.map_err(|_| config_error("TLS certificate framing is invalid"))?;
        certificates.push(CertificateDer::from(decode_public(block)?));
    }
    *count = count
        .checked_add(certificates.len())
        .ok_or_else(|| config_error("TLS certificate count overflow"))?;
    Ok(certificates)
}

/// Decode once into an owned zeroizing destination and borrow it during native key loading.
fn compile_signing_key(input: &[u8], policy: &TlsConfig) -> DriverResult<Arc<dyn SigningKey>> {
    let document =
        Document::parse(input, Role::PrivateKey, pem_limits(policy, 1)).map_err(|_| {
            config_error(
                "TLS private key file must contain exactly one supported key within admission",
            )
        })?;
    let block = document
        .blocks()
        .next()
        .ok_or_else(|| config_error("TLS private key is absent"))?
        .map_err(|_| config_error("TLS private key framing is invalid"))?;
    let kind = block.kind();
    let mut output = Zeroizing::new(Vec::new());
    output
        .try_reserve_exact(block.decoded_len())
        .map_err(|_| config_error("TLS key DER allocation failed"))?;
    output.resize(block.decoded_len(), 0);
    block
        .decode_into(&mut output)
        .map_err(|_| config_error("TLS private key encoding is invalid"))?;
    let key = match kind {
        Kind::Pkcs8PrivateKey => PrivateKeyDer::Pkcs8(output.as_slice().into()),
        Kind::Pkcs1PrivateKey => PrivateKeyDer::Pkcs1(output.as_slice().into()),
        Kind::Sec1PrivateKey => PrivateKeyDer::Sec1(output.as_slice().into()),
        _ => return Err(config_error("TLS private key role is invalid")),
    };
    sign::any_supported_type(&key)
        .map_err(|_| config_error("TLS private key is not supported by the explicit provider"))
}

/// Every queued compiler and crypto loop shares the caller's original absolute authority.
fn check_deadline(deadline: Instant) -> DriverResult<()> {
    if Instant::now() >= deadline {
        return Err(DriverError::Timeout(Duration::ZERO));
    }
    Ok(())
}

/// Supplied local intermediates must form one internally valid, ordered chain.
/// A missing remote trust anchor remains a peer decision, not an inferred local grant.
fn validate_local_chain(chain: &[CertificateDer<'_>], deadline: Instant) -> DriverResult<()> {
    let mut unique = BTreeSet::new();
    let mut parsed = Vec::with_capacity(chain.len());
    for certificate in chain {
        let fingerprint: [u8; 32] = Sha256::digest(certificate.as_ref()).into();
        if !unique.insert(fingerprint) {
            return Err(config_error("MMS client chain repeats a certificate"));
        }
        let (_, certificate) = parse_x509_certificate(certificate.as_ref())
            .map_err(|_| config_error("MMS client chain certificate is invalid"))?;
        parsed.push(certificate);
    }
    for (index, pair) in parsed.windows(2).enumerate() {
        check_deadline(deadline)?;
        let child = &pair[0];
        let parent = &pair[1];
        let constraints = parent
            .basic_constraints()
            .map_err(|_| config_error("MMS client issuer constraints are invalid"))?
            .ok_or_else(|| config_error("MMS client issuer requires CA constraints"))?;
        let subordinate_ca = parsed[1..index + 1]
            .iter()
            .filter(|certificate| certificate.subject() != certificate.issuer())
            .count();
        if !constraints.value.ca
            || constraints
                .value
                .path_len_constraint
                .is_some_and(|limit| subordinate_ca > limit as usize)
            || parent
                .key_usage()
                .map_err(|_| config_error("MMS client issuer key usage is invalid"))?
                .is_some_and(|usage| !usage.value.key_cert_sign())
        {
            return Err(config_error(
                "MMS client issuer does not permit this certificate chain",
            ));
        }
        if child.issuer() != parent.subject()
            || !signature::matches_key(&child.signature_algorithm, parent.public_key())?
            || child.verify_signature(Some(parent.public_key())).is_err()
        {
            return Err(config_error(
                "MMS client chain signature or issuer does not match",
            ));
        }
    }
    if parsed
        .first()
        .ok_or_else(|| config_error("MMS client chain is empty"))?
        .key_usage()
        .map_err(|_| config_error("MMS client key usage is invalid"))?
        .is_some_and(|usage| !usage.value.digital_signature())
    {
        return Err(config_error(
            "MMS client leaf does not permit digital signatures",
        ));
    }
    Ok(())
}

/// Authenticated current CRLs cannot authorize an already-revoked local identity.
/// Only an actual issuer-key signature relation admits this comparison; equal names do not.
fn reject_revoked_local_chain(
    chain: &[CertificateDer<'_>],
    crl: &CertificateRevocationList<'_>,
    issuers: &[CertificateDer<'_>],
    deadline: Instant,
) -> DriverResult<()> {
    let mut revoked_serials = BTreeSet::new();
    for revoked in crl.iter_revoked_certificates() {
        check_deadline(deadline)?;
        revoked_serials.insert(revoked.raw_serial());
    }
    for original in chain {
        check_deadline(deadline)?;
        let (_, certificate) = parse_x509_certificate(original.as_ref())
            .map_err(|_| config_error("MMS client chain certificate is invalid"))?;
        if !revoked_serials.contains(&certificate.raw_serial()) {
            continue;
        }
        for original_issuer in issuers {
            check_deadline(deadline)?;
            let (_, issuer) = parse_x509_certificate(original_issuer.as_ref())
                .map_err(|_| config_error("CRL issuer certificate is invalid"))?;
            if certificate.issuer() == issuer.subject()
                && crl.issuer() == issuer.subject()
                && signature::matches_key(&certificate.signature_algorithm, issuer.public_key())?
                && crl.verify_signature(issuer.public_key()).is_ok()
                && certificate
                    .verify_signature(Some(issuer.public_key()))
                    .is_ok()
            {
                return Err(config_error(
                    "MMS local client certificate chain is revoked",
                ));
            }
        }
    }
    Ok(())
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
#[path = "../../tests/unit/tls.rs"]
mod tests;
