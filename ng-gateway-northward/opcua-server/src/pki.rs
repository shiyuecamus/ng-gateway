//! Self-managed PKI lifecycle for the OPC UA Server plugin.
//!
//! # Why we don't rely on `async-opcua-server`'s default keypair generation
//!
//! `async-opcua-server 0.18` will auto-create a self-signed certificate on
//! first start when `create_sample_keypair(true)` is set, but its `From`
//! conversion `(ApplicationDescription, Option<Vec<String>>) -> X509Data` is
//! always invoked with `addresses: None` (see `async-opcua-server::server::
//! Server::new_from_builder`). The resulting certificate's `subjectAltName`
//! list is therefore limited to `application_uri` + `localhost` + the local
//! hostname + the host's local NIC IPs. This breaks two important production
//! deployment shapes:
//!
//! - **Multi-interface appliance**: the address clients use on a 10GE or
//!   onboard network may differ from the machine's default hostname or
//!   address. Strict OPC UA clients then reject a certificate missing that
//!   address with `Bad_CertificateHostNameInvalid`.
//! - **Operator-supplied endpoint names** (LAN DNS aliases and routed
//!   addresses): the server builder does not pass these to certificate generation.
//!
//! By managing the certificate ourselves we get a deterministic SAN list
//! `[uri = application_uri] + [advertised hosts] + [localhost, 127.0.0.1,
//! ::1]` and can react to configuration drift. Exported SAN values are parsed
//! from the actual certificate, including any extra names inserted by the stack.
//!
//! # Stable operator identity
//!
//! Each successful generation persists a `cert.intent` file containing the
//! sha256 hash of the inputs that shaped the certificate's identity:
//! `application_uri`, sorted advertised hosts, sorted extra alt hostnames.
//! On startup we compare the on-disk hash with the hash of the current
//! configuration and choose between two reconciliation decisions:
//!
//! - `GenerateFirst`        — no cert on disk yet; generate one.
//! - `KeepExisting`         — the certificate still matches, including when
//!   it is approaching expiry. The monitor reports its health.
//!
//! An identity mismatch fails before changing any certificate file. A restart
//! must not silently mint a new public key that existing customers have not
//! placed in their TrustLists. Renewal requires a staged operator workflow.
//!
//! # Daily expiry monitor
//!
//! `run_expiry_monitor` is a long-running task spawned by the connector. It
//! polls the on-disk cert every 24 hours and emits structured `tracing` logs
//! at `WARN` (≤ `warn_days`) or `ERROR` (≤ 3 days, or already expired).

use crate::protocol::EndpointAddr;
use chrono::{DateTime, Utc};
use ng_gateway_runtime::admission::ByteBudget;
use ng_gateway_sdk::{
    error::{NorthwardError, NorthwardResult},
    log::fields as log_fields,
    northward::opcua_server::{OpcuaServerCertSummary, PublicCertificate},
};
use opcua_crypto::{CertificateStore, X509Data, X509};
use opcua_types::{
    admission::{DecodeScope, Decoded},
    ApplicationDescription, ApplicationType, LocalizedText, UAString,
};
use sha2::{Digest, Sha256};
use std::{
    fs,
    net::{Ipv4Addr, Ipv6Addr},
    path::{Path, PathBuf},
    str::FromStr,
    time::Duration,
};
use tokio::time::{interval, MissedTickBehavior};
use tokio_util::sync::CancellationToken;
use tracing::{error, info, warn};
use x509_parser::{extensions::GeneralName, parse_x509_certificate};

/// Relative path of the application instance certificate (DER) inside `pki_dir`.
const CERT_REL_PATH: &str = "own/cert.der";
/// Relative path of the application instance private key (PEM) inside `pki_dir`.
const PKEY_REL_PATH: &str = "private/private.pem";
/// Relative path of the cert intent hash sidecar file inside `pki_dir`.
const INTENT_REL_PATH: &str = "own/cert.intent";
/// Critical-level expiry threshold (in days). Certificates within this window
/// are surfaced as `tracing::error!` without changing the live identity.
const CERT_CRITICAL_EXPIRY_DAYS: i64 = 3;
/// Polling interval of `run_expiry_monitor`.
const EXPIRY_MONITOR_INTERVAL: Duration = Duration::from_secs(24 * 60 * 60);
/// Default validity period of newly minted certificates (matches async-opcua's default).
const DEFAULT_CERT_DURATION_DAYS: u32 = 365;

fn days_until_expiry(not_after: DateTime<Utc>, now: DateTime<Utc>) -> i64 {
    (not_after - now).num_seconds().div_euclid(86_400)
}

fn health_at(
    not_before: DateTime<Utc>,
    not_after: DateTime<Utc>,
    now: DateTime<Utc>,
    warn_days: u32,
) -> (i64, &'static str) {
    let days = days_until_expiry(not_after, now);
    let health = if now < not_before {
        "not_yet_valid"
    } else if now >= not_after {
        "expired"
    } else if days <= i64::from(warn_days) {
        "expiring"
    } else {
        "healthy"
    };
    (days, health)
}

/// Read one complete regular certificate synchronously under the caller's actual worker owner.
/// The returned DTO retains its original byte responsibility through encoding.
pub fn read_public_certificate(
    pki_dir: &Path,
    active: &CertSummary,
    warn_days: u32,
    budget: &ByteBudget,
) -> NorthwardResult<Decoded<PublicCertificate>> {
    let scope = DecodeScope::new(budget);
    let certificate = CertificateStore::read_cert(
        &pki_dir.join(CERT_REL_PATH),
        scope.child().map_err(certificate_read_error)?,
    )
    .map_err(certificate_read_error)?;
    let der = certificate.as_der();
    if <[u8; 32]>::from(Sha256::digest(der)) != active.sha256 {
        return Err(NorthwardError::ConfigurationError {
            message: "server certificate changed outside the active instance".into(),
        });
    }
    let der_base64 = scope
        .format(format_args!(
            "{}",
            base64::display::Base64Display::new(der, &base64::engine::general_purpose::STANDARD,)
        ))
        .map_err(certificate_read_error)?;
    let mut digest_text = [0u8; 64];
    hex::encode_to_slice(active.sha256, &mut digest_text).map_err(|error| {
        NorthwardError::RuntimeError {
            reason: error.to_string(),
        }
    })?;
    let digest_text =
        std::str::from_utf8(&digest_text).map_err(|error| NorthwardError::RuntimeError {
            reason: error.to_string(),
        })?;
    let sha256_hex = scope
        .format(format_args!("{digest_text}"))
        .map_err(certificate_read_error)?;
    let summary = active
        .public_summary(&scope, warn_days)
        .map_err(certificate_read_error)?;
    Ok(scope.finish(PublicCertificate {
        der_base64,
        sha256_hex,
        summary,
    }))
}

/// Resource failure remains distinct from invalid or unavailable public material.
fn certificate_read_error(error: opcua_types::Error) -> NorthwardError {
    match error.status() {
        opcua_types::StatusCode::BadEncodingLimitsExceeded
        | opcua_types::StatusCode::BadOutOfMemory => NorthwardError::ResourceExhausted {
            resource: "OPC UA public certificate work".into(),
        },
        _ => NorthwardError::ConfigurationError {
            message: format!("server certificate cannot be read: {error}"),
        },
    }
}

#[cfg(test)]
const TEST_PRODUCT_URI: &str = "urn:ng:opcua-server:test";

/// Stable inputs that fully determine the certificate's identity surface.
///
/// Two `CertIntent` instances hash to the same value iff they would produce a
/// certificate that is interchangeable for OPC UA validation purposes.
#[derive(Debug, Clone)]
pub struct CertIntent {
    /// Server `ApplicationUri`; becomes the first URI SAN entry.
    pub application_uri: String,
    /// Hosts extracted from `advertised_endpoints` (sorted, deduplicated).
    /// Each becomes a DNS or IP SAN depending on parsing.
    ///
    /// This list is the single source of truth for the certificate's
    /// `subjectAltName` host coverage — operators add every hostname / IP a
    /// client might dial directly to `advertised_endpoints` and the PKI layer
    /// picks them up from here.
    pub advertised_hosts: Vec<String>,
}

impl CertIntent {
    /// Build a `CertIntent` from typed inputs, performing sort + dedup so the
    /// resulting hash is order-insensitive.
    pub fn new(application_uri: impl Into<String>, advertised: &[EndpointAddr]) -> Self {
        let mut advertised_hosts: Vec<String> = advertised.iter().map(|e| e.host.clone()).collect();
        advertised_hosts.sort();
        advertised_hosts.dedup();

        Self {
            application_uri: application_uri.into(),
            advertised_hosts,
        }
    }

    /// SHA-256 hex digest of `(application_uri, sorted hosts)`.
    ///
    /// The format pinned here is part of the on-disk contract — changing it
    /// would invalidate every existing `cert.intent` file in the field. Use a
    /// new sidecar filename if a future revision needs a different format.
    pub fn hash(&self) -> String {
        let mut hasher = Sha256::new();
        hasher.update(b"opcua-server-cert-intent:boot\n");
        hasher.update(b"application_uri=");
        hasher.update(self.application_uri.as_bytes());
        hasher.update(b"\n");
        hasher.update(b"advertised_hosts=");
        for h in &self.advertised_hosts {
            hasher.update(h.as_bytes());
            hasher.update(b"\x1f"); // ASCII unit separator, never legal inside a hostname
        }
        hex::encode(hasher.finalize())
    }

    /// All hostnames + IPs that should land in the certificate's SAN list.
    ///
    /// `localhost`, `127.0.0.1`, `::1` are always included so loopback / dev
    /// connections work out of the box.
    pub fn san_addresses(&self) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for h in &self.advertised_hosts {
            push_unique(&mut out, h.clone());
        }
        push_unique(&mut out, "localhost".to_string());
        push_unique(&mut out, "127.0.0.1".to_string());
        push_unique(&mut out, "::1".to_string());
        out
    }
}

fn push_unique(out: &mut Vec<String>, item: String) {
    if !out.iter().any(|x| x.eq_ignore_ascii_case(&item)) {
        out.push(item);
    }
}

/// Plugin-controlled summary of the on-disk certificate, surfaced through the
/// inspector capability so operators can sanity-check from the UI / API.
#[derive(Debug, Clone)]
pub struct CertSummary {
    /// Exact active DER identity; the legacy display thumbprint never authorizes a file replacement.
    pub sha256: [u8; 32],
    /// SHA-1 hex thumbprint (matches what KepServer / UaExpert display).
    pub thumbprint_hex: String,
    /// X.500 Common Name (typically the gateway application name).
    pub common_name: String,
    /// First URI SAN; should equal `application_uri`.
    pub san_uri: String,
    /// DNS / hostname SAN entries (de-duped from `CertIntent`).
    pub san_hostnames: Vec<String>,
    /// IP-literal SAN entries (de-duped from `CertIntent`).
    pub san_ips: Vec<String>,
    /// Validity period start.
    pub not_before: DateTime<Utc>,
    /// Validity period end.
    pub not_after: DateTime<Utc>,
    /// Days until expiry (negative if already expired).
    pub days_to_expiry: i64,
    /// One of `"healthy"`, `"expiring"`, `"expired"`, `"not_yet_valid"`.
    pub health: &'static str,
}

impl CertSummary {
    /// Admit every owned metadata string and vector before copying the immutable active summary.
    pub(crate) fn public_summary(
        &self,
        scope: &DecodeScope,
        warn_days: u32,
    ) -> opcua_types::EncodingResult<OpcuaServerCertSummary> {
        let mut san_hostnames = scope.vector::<String>(self.san_hostnames.len())?;
        for name in &self.san_hostnames {
            san_hostnames.push(scope.format(format_args!("{name}"))?);
        }
        let mut san_ips = scope.vector::<String>(self.san_ips.len())?;
        for address in &self.san_ips {
            san_ips.push(scope.format(format_args!("{address}"))?);
        }
        let (days_to_expiry, health) =
            health_at(self.not_before, self.not_after, Utc::now(), warn_days);
        Ok(OpcuaServerCertSummary {
            thumbprint_hex: scope.format(format_args!("{}", self.thumbprint_hex))?,
            common_name: scope.format(format_args!("{}", self.common_name))?,
            san_uri: scope.format(format_args!("{}", self.san_uri))?,
            san_hostnames,
            san_ips,
            not_before: self.not_before,
            not_after: self.not_after,
            days_to_expiry,
            health: scope.format(format_args!("{health}"))?,
        })
    }

    /// Re-evaluate wall-clock validity without changing the active identity.
    pub fn refreshed(&self, warn_days: u32) -> Self {
        let mut summary = self.clone();
        (summary.days_to_expiry, summary.health) =
            health_at(self.not_before, self.not_after, Utc::now(), warn_days);
        summary
    }

    /// Build a summary from a parsed cert + the intent that shaped its SAN.
    pub fn build(cert: &X509, intent: &CertIntent, warn_days: u32) -> Result<Self, NorthwardError> {
        let common_name = cert
            .common_name()
            .map_err(|e| NorthwardError::ConfigurationError {
                message: format!("certificate common name not readable: {e}"),
            })?
            .to_string();
        let not_before = cert
            .not_before()
            .map_err(|e| NorthwardError::ConfigurationError {
                message: format!("certificate not_before not readable: {e}"),
            })?;
        let not_after = cert
            .not_after()
            .map_err(|e| NorthwardError::ConfigurationError {
                message: format!("certificate not_after not readable: {e}"),
            })?;
        let (days_to_expiry, health) = health_at(not_before, not_after, Utc::now(), warn_days);

        let der = cert.as_der();
        let (remainder, parsed) =
            parse_x509_certificate(der).map_err(|error| NorthwardError::ConfigurationError {
                message: format!("certificate DER cannot be parsed: {error}"),
            })?;
        if !remainder.is_empty() {
            return Err(NorthwardError::ConfigurationError {
                message: "certificate DER has trailing data".into(),
            });
        }
        let san = parsed
            .subject_alternative_name()
            .map_err(|error| NorthwardError::ConfigurationError {
                message: format!("certificate SAN cannot be parsed: {error}"),
            })?
            .ok_or_else(|| NorthwardError::ConfigurationError {
                message: "certificate has no subjectAltName".into(),
            })?;
        let mut san_uris = Vec::new();
        let mut san_hostnames = Vec::new();
        let mut san_ips = Vec::new();
        for name in &san.value.general_names {
            match name {
                GeneralName::URI(uri) => san_uris.push((*uri).to_owned()),
                GeneralName::DNSName(host) => san_hostnames.push((*host).to_owned()),
                GeneralName::IPAddress(bytes) => {
                    let address = match bytes.len() {
                        4 => Ipv4Addr::new(bytes[0], bytes[1], bytes[2], bytes[3]).to_string(),
                        16 => {
                            let octets: [u8; 16] = (*bytes).try_into().map_err(|_| {
                                NorthwardError::ConfigurationError {
                                    message: "certificate has an invalid IPv6 SAN".into(),
                                }
                            })?;
                            Ipv6Addr::from(octets).to_string()
                        }
                        _ => {
                            return Err(NorthwardError::ConfigurationError {
                                message: "certificate has an invalid IP SAN".into(),
                            });
                        }
                    };
                    san_ips.push(address);
                }
                _ => {}
            }
        }
        if san_uris.len() != 1 || san_uris[0] != intent.application_uri {
            return Err(NorthwardError::ConfigurationError {
                message: "certificate ApplicationUri SAN does not match configured identity".into(),
            });
        }
        let (required_hostnames, required_ips) = split_hosts_and_ips(&intent.san_addresses());
        if required_hostnames.iter().any(|required| {
            !san_hostnames
                .iter()
                .any(|actual| actual.eq_ignore_ascii_case(required))
        }) || required_ips
            .iter()
            .any(|required| !san_ips.contains(required))
        {
            return Err(NorthwardError::ConfigurationError {
                message: "certificate SAN does not cover configured endpoint addresses".into(),
            });
        }

        Ok(Self {
            sha256: Sha256::digest(cert.as_der()).into(),
            thumbprint_hex: cert
                .thumbprint()
                .map_err(|error| NorthwardError::ConfigurationError {
                    message: format!("server certificate cannot be encoded: {error}"),
                })?
                .as_hex_string(),
            common_name,
            san_uri: san_uris[0].clone(),
            san_hostnames,
            san_ips,
            not_before,
            not_after,
            days_to_expiry,
            health,
        })
    }
}

fn split_hosts_and_ips(addresses: &[String]) -> (Vec<String>, Vec<String>) {
    let mut hostnames = Vec::new();
    let mut ips = Vec::new();
    for raw in addresses {
        if Ipv4Addr::from_str(raw).is_ok() || Ipv6Addr::from_str(raw).is_ok() {
            ips.push(raw.clone());
        } else {
            hostnames.push(raw.clone());
        }
    }
    (hostnames, ips)
}

/// What the reconciliation decided to do with the on-disk certificate.
#[derive(Debug, Clone)]
pub enum ReconcileDecision {
    /// No pair or initialization witness exists; initial provisioning may generate.
    /// Complete loss of all local facts requires an external provisioning witness.
    GenerateFirst,
    /// Cert exists and its identity matches; expiry is reported separately.
    KeepExisting {
        days_to_expiry: i64,
        not_yet_valid: bool,
    },
}

/// Compare on-disk PKI state with the desired `intent`, returning the action
/// the caller should take **before** `ServerBuilder.build()` is invoked.
///
/// This function performs file-system reads only; it never writes.
pub fn reconcile(
    pki_dir: &Path,
    intent: &CertIntent,
    budget: &ByteBudget,
) -> NorthwardResult<ReconcileDecision> {
    let cert_path = pki_dir.join(CERT_REL_PATH);
    let pkey_path = pki_dir.join(PKEY_REL_PATH);
    let intent_path = pki_dir.join(INTENT_REL_PATH);

    if !cert_path.exists() && !pkey_path.exists() {
        return match fs::symlink_metadata(&intent_path) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                Ok(ReconcileDecision::GenerateFirst)
            }
            Ok(_) => Err(NorthwardError::ConfigurationError {
                message: "OPC UA server identity material is missing while its initialization witness remains".into(),
            }),
            Err(error) => Err(NorthwardError::ConfigurationError {
                message: format!("cannot inspect OPC UA identity initialization witness: {error}"),
            }),
        };
    }
    if !cert_path.exists() || !pkey_path.exists() {
        return Err(NorthwardError::ConfigurationError {
            message: "OPC UA server certificate and private key are incomplete".into(),
        });
    }

    let recorded_intent = read_intent_file(&intent_path)?;
    let want_hash = intent.hash();
    let recorded_hash_matches = recorded_intent.as_deref().map(str::trim) == Some(&want_hash);

    if !recorded_hash_matches {
        let reason = match recorded_intent.as_deref() {
            Some(prev) => format!(
                "configuration drift detected (recorded intent hash {} != current {})",
                prev.trim(),
                want_hash
            ),
            None => format!(
                "missing or unreadable cert.intent sidecar; assuming drift to current intent {}",
                want_hash
            ),
        };
        return Err(NorthwardError::ConfigurationError {
            message: format!(
                "OPC UA server identity changed; staged certificate rotation is required: {reason}"
            ),
        });
    }

    let cert = load_cert(pki_dir, budget)?.ok_or_else(|| NorthwardError::ConfigurationError {
        message: "OPC UA server certificate disappeared during reconciliation".into(),
    })?;
    let not_after = cert
        .not_after()
        .map_err(|e| NorthwardError::ConfigurationError {
            message: format!(
                "existing certificate at {} has unreadable not_after: {e}",
                cert_path.display()
            ),
        })?;
    let not_before = cert
        .not_before()
        .map_err(|error| NorthwardError::ConfigurationError {
            message: format!("existing certificate has unreadable not_before: {error}"),
        })?;
    let now = Utc::now();
    Ok(ReconcileDecision::KeepExisting {
        days_to_expiry: days_until_expiry(not_after, now),
        not_yet_valid: now < not_before,
    })
}

/// Read the `cert.intent` sidecar.
///
/// `Ok(None)` when the file is absent — distinct from `Err(_)` which signals
/// an actual IO problem the caller should bubble up.
fn read_intent_file(intent_path: &Path) -> NorthwardResult<Option<String>> {
    if !intent_path.exists() {
        return Ok(None);
    }
    fs::read_to_string(intent_path)
        .map(Some)
        .map_err(|e| NorthwardError::ConfigurationError {
            message: format!(
                "failed to read certificate intent sidecar {}: {e}",
                intent_path.display()
            ),
        })
}

/// Write the current intent hash to `pki_dir/own/cert.intent`.
fn write_intent_file(pki_dir: &Path, hash: &str) -> NorthwardResult<()> {
    let path = pki_dir.join(INTENT_REL_PATH);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| NorthwardError::ConfigurationError {
            message: format!("failed to create directory {}: {e}", parent.display()),
        })?;
    }
    fs::write(&path, hash).map_err(|e| NorthwardError::ConfigurationError {
        message: format!("failed to write {} : {e}", path.display()),
    })
}

/// Generate a new application instance certificate with a fully-customised
/// SAN list, persist it to `pki_dir/own/cert.der` + `pki_dir/private/private.pem`,
/// and record the intent hash.
fn generate_and_persist(
    pki_dir: &Path,
    application_name: &str,
    product_uri: &str,
    intent: &CertIntent,
    budget: &ByteBudget,
) -> NorthwardResult<X509> {
    ensure_pki_dirs(pki_dir)?;

    // We synthesise an `ApplicationDescription` and feed it into
    // `async-opcua-crypto`'s public `From<(ApplicationDescription,
    // Option<Vec<String>>)> for X509Data` impl. That impl is what guarantees:
    //   - the first SAN entry is `application_uri` (URI form),
    //   - `addresses` we supply are added (parsed as IP or DNS automatically),
    //   - `localhost`, the local computer name and host NIC IPs are added too.
    //
    // The stack may add hosts from the local machine. The operator-controlled
    // list is passed via `addresses`, and the resulting DER is checked before
    // its SAN is shown to the operator.
    let app_desc = ApplicationDescription {
        application_uri: UAString::from(intent.application_uri.as_str()),
        product_uri: UAString::from(product_uri),
        application_name: LocalizedText::new("", application_name),
        application_type: ApplicationType::Server,
        gateway_server_uri: UAString::null(),
        discovery_profile_uri: UAString::null(),
        discovery_urls: None,
    };
    let mut x509_data: X509Data = (app_desc, Some(intent.san_addresses())).into();
    // Force CN / O / OU back to the operator-visible application name so the
    // certificate self-renders consistently in client-side trust dialogs.
    x509_data.common_name = application_name.to_string();
    x509_data.organization = application_name.to_string();
    x509_data.organizational_unit = application_name.to_string();
    x509_data.certificate_duration_days = DEFAULT_CERT_DURATION_DAYS;

    let cert_path = pki_dir.join(CERT_REL_PATH);
    let pkey_path = pki_dir.join(PKEY_REL_PATH);
    let (cert, _) = CertificateStore::create_certificate_and_key(
        &x509_data,
        false, // first installation cannot overwrite an existing identity
        &cert_path,
        &pkey_path,
        DecodeScope::new(budget),
    )
    .map_err(|e| NorthwardError::ConfigurationError {
        message: format!("failed to generate self-signed certificate: {e}"),
    })?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&pkey_path, fs::Permissions::from_mode(0o600)).map_err(|error| {
            NorthwardError::ConfigurationError {
                message: format!("cannot restrict OPC UA private key: {error}"),
            }
        })?;
    }

    write_intent_file(pki_dir, &intent.hash())?;
    Ok(cert)
}

/// One-shot PKI bootstrap that owns the full reconcile / initial generate /
/// load / summary pipeline.
///
/// This is the **single entry point** the connector uses to materialise an
/// on-disk application instance certificate. It guarantees that, on success:
///
/// 1. `pki_dir/own/cert.der` and `pki_dir/private/private.pem` exist and match
///    the supplied `intent`; an identity change cannot silently rotate them.
/// 2. A fresh `CertSummary` describing that on-disk pair has been computed
///    and an INFO-level `OPC UA Server PKI summary` log line has been emitted
///    so first-line operator triage works without poking the file system.
///
/// # Why it lives at connector scope (not session scope)
///
/// The OPC UA Server plugin used to perform reconcile + RSA key generation
/// inside `Connector::connect()` — but RSA-2048 keypair generation is a
/// blocking, CPU-bound operation that can take **multiple seconds** in
/// debug builds (under `lldb`/`gdb`) or on weak hardware. That work
/// previously fell **inside** the host's
/// `start_app_with_policy(SyncWaitConnected { timeout_ms })` window, so
/// adding a brand-new app from the API used to surface as `Plugin
/// connection timeout after 5000 ms` — even though the server actually
/// finished bootstrap a few tens of milliseconds later.
///
/// Promoting this work to `Connector::new` (i.e. `from_init`) takes the
/// PKI cost **out of the connect-timeout window**: by the time the
/// supervisor calls `connect()` on the first attempt, the cert is already
/// on disk and `reconcile()` returns `KeepExisting`, so `connect()`
/// completes in milliseconds.
///
/// # Notes
/// - This function is fully synchronous (no `tokio::spawn`, no async I/O)
///   and may block for up to a few seconds on the very first call per
///   `app_id` while a fresh RSA keypair is generated. Subsequent calls
///   for the same `app_id` go through the `KeepExisting` fast path.
/// - Callers must keep this blocking work off an async worker. The connector
///   uses bounded `block_in_place` so factory cancellation cannot detach a
///   still-mutating PKI task.
pub fn prepare_for_runtime(
    pki_dir: &Path,
    application_name: &str,
    product_uri: &str,
    intent: &CertIntent,
    warn_days: u32,
    app_id: i32,
    budget: &ByteBudget,
) -> NorthwardResult<CertSummary> {
    ensure_pki_dirs(pki_dir)?;

    let decision = reconcile(pki_dir, intent, budget)?;
    match &decision {
        ReconcileDecision::GenerateFirst => {
            info!(
                target: log_fields::TARGET_PLUGIN,
                source = log_fields::SOURCE_PLUGIN,
                plugin_type = "opcua-server",
                app_id = app_id,
                "opcua-server PKI: no certificate on disk; generating fresh self-signed pair"
            );
        }
        ReconcileDecision::KeepExisting {
            days_to_expiry,
            not_yet_valid,
        } => {
            if *not_yet_valid {
                error!(
                    target: log_fields::TARGET_PLUGIN,
                    source = log_fields::SOURCE_PLUGIN,
                    plugin_type = "opcua-server",
                    app_id,
                    "opcua-server PKI: certificate is not yet valid; operator attention required"
                );
            } else if *days_to_expiry < 0 {
                error!(
                    target: log_fields::TARGET_PLUGIN,
                    source = log_fields::SOURCE_PLUGIN,
                    plugin_type = "opcua-server",
                    app_id,
                    days_to_expiry,
                    "opcua-server PKI: expired certificate identity retained; operator renewal required"
                );
            } else if *days_to_expiry <= i64::from(warn_days) {
                warn!(
                    target: log_fields::TARGET_PLUGIN,
                    source = log_fields::SOURCE_PLUGIN,
                    plugin_type = "opcua-server",
                    app_id,
                    days_to_expiry,
                    "opcua-server PKI: certificate approaching expiry; operator renewal required"
                );
            } else {
                info!(
                    target: log_fields::TARGET_PLUGIN,
                    source = log_fields::SOURCE_PLUGIN,
                    plugin_type = "opcua-server",
                    app_id,
                    days_to_expiry,
                    "opcua-server PKI: certificate identity matches; reusing"
                );
            }
        }
    }

    if matches!(decision, ReconcileDecision::GenerateFirst) {
        // RSA-2048 keypair generation + X509 self-sign happens here. This
        // is the one-time cost we pulled out of the connect-timeout path.
        generate_and_persist(pki_dir, application_name, product_uri, intent, budget)?;
    }

    let cert = load_cert(pki_dir, budget)?.ok_or_else(|| NorthwardError::ConfigurationError {
        message: format!(
            "expected certificate at {} after reconcile but none was loaded",
            pki_dir.display()
        ),
    })?;
    {
        let private_key = CertificateStore::read_private_key(
            &pki_dir.join(PKEY_REL_PATH),
            DecodeScope::new(budget),
        )
        .map_err(|error| match error.status() {
            opcua_types::StatusCode::BadEncodingLimitsExceeded
            | opcua_types::StatusCode::BadOutOfMemory => NorthwardError::ResourceExhausted {
                resource: "OPC UA server private-key work".into(),
            },
            _ => NorthwardError::ConfigurationError {
                message: format!("server private key cannot be read: {error}"),
            },
        })?;
        if !cert.matches_private_key(&private_key) {
            return Err(NorthwardError::ConfigurationError {
                message: "server certificate and private key do not match".into(),
            });
        }
    }
    let summary = CertSummary::build(&cert, intent, warn_days)?;
    log_pki_summary(&summary, app_id);
    Ok(summary)
}

/// Make sure all directories under `pki_dir` that the lifecycle touches exist.
pub fn ensure_pki_dirs(pki_dir: &Path) -> NorthwardResult<()> {
    fs::create_dir_all(pki_dir).map_err(|error| NorthwardError::ConfigurationError {
        message: format!("failed to create PKI owner directory: {error}"),
    })?;
    protect_private_directory(pki_dir)?;
    for sub in &["own", "private", "trusted", "rejected", "issuers"] {
        let dir = pki_dir.join(sub);
        fs::create_dir_all(&dir).map_err(|e| NorthwardError::ConfigurationError {
            message: format!("failed to create PKI subdir {}: {e}", dir.display()),
        })?;
        protect_private_directory(&dir)?;
    }
    Ok(())
}

fn protect_private_directory(path: &Path) -> NorthwardResult<()> {
    let metadata =
        fs::symlink_metadata(path).map_err(|error| NorthwardError::ConfigurationError {
            message: format!("cannot inspect PKI directory {}: {error}", path.display()),
        })?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err(NorthwardError::ConfigurationError {
            message: format!("PKI directory {} is not a real directory", path.display()),
        });
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).map_err(|error| {
            NorthwardError::ConfigurationError {
                message: format!("cannot restrict PKI directory {}: {error}", path.display()),
            }
        })?;
    }
    Ok(())
}

/// Read the on-disk certificate (if any) and parse it.
pub fn load_cert(pki_dir: &Path, budget: &ByteBudget) -> NorthwardResult<Option<X509>> {
    let path = pki_dir.join(CERT_REL_PATH);
    match fs::symlink_metadata(&path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(NorthwardError::ConfigurationError {
                message: format!("certificate cannot be inspected: {error}"),
            })
        }
        Ok(_) => {}
    }
    CertificateStore::read_cert(&path, DecodeScope::new(budget))
        .map(Some)
        .map_err(certificate_read_error)
}

/// Emit a single `INFO`-level log line summarising the live certificate, so
/// any first-line operator triage of "why doesn't KepServer connect?" has the
/// thumbprint, validity, and full SAN footprint at hand.
pub fn log_pki_summary(summary: &CertSummary, app_id: i32) {
    info!(
        target: log_fields::TARGET_PLUGIN,
        source = log_fields::SOURCE_PLUGIN,
        plugin_type = "opcua-server",
        app_id = app_id,
        thumbprint = %summary.thumbprint_hex,
        common_name = %summary.common_name,
        san_uri = %summary.san_uri,
        san_hostnames = ?summary.san_hostnames,
        san_ips = ?summary.san_ips,
        not_before = %summary.not_before,
        not_after = %summary.not_after,
        days_to_expiry = summary.days_to_expiry,
        health = summary.health,
        "OPC UA Server PKI summary"
    );
}

/// Long-running daily monitor that re-reads the on-disk certificate and emits
/// `WARN` (≤ `warn_days`) or `ERROR` (≤ 3 days, or expired) `tracing` events.
///
/// Lives at connector scope (not session scope) so it survives reconnect
/// attempts; cancelled when the connector shuts down via `shutdown`.
pub async fn run_expiry_monitor(
    pki_dir: PathBuf,
    application_uri: String,
    warn_days: u32,
    app_id: i32,
    shutdown: CancellationToken,
    budget: ByteBudget,
) {
    let mut tick = interval(EXPIRY_MONITOR_INTERVAL);
    tick.set_missed_tick_behavior(MissedTickBehavior::Skip);

    loop {
        tokio::select! {
            biased;
            _ = shutdown.cancelled() => {
                info!(
                    target: log_fields::TARGET_PLUGIN,
                    source = log_fields::SOURCE_PLUGIN,
                    plugin_type = "opcua-server",
                    app_id = app_id,
                    "OPC UA Server certificate expiry monitor stopped"
                );
                break;
            }
            _ = tick.tick() => {
                inspect_and_emit(&pki_dir, &application_uri, warn_days, app_id, &budget);
            }
        }
    }
}

fn inspect_and_emit(
    pki_dir: &Path,
    application_uri: &str,
    warn_days: u32,
    app_id: i32,
    budget: &ByteBudget,
) {
    let cert = match load_cert(pki_dir, budget) {
        Ok(Some(c)) => c,
        Ok(None) => {
            warn!(
                target: log_fields::TARGET_PLUGIN,
                source = log_fields::SOURCE_PLUGIN,
                plugin_type = "opcua-server",
                app_id = app_id,
                "OPC UA Server expiry monitor: certificate file not present"
            );
            return;
        }
        Err(e) => {
            error!(
                target: log_fields::TARGET_PLUGIN,
                source = log_fields::SOURCE_PLUGIN,
                plugin_type = "opcua-server",
                app_id = app_id,
                error = %e,
                "OPC UA Server expiry monitor: failed to load certificate"
            );
            return;
        }
    };
    let not_after = match cert.not_after() {
        Ok(t) => t,
        Err(e) => {
            error!(
                target: log_fields::TARGET_PLUGIN,
                source = log_fields::SOURCE_PLUGIN,
                plugin_type = "opcua-server",
                app_id = app_id,
                error = ?e,
                "OPC UA Server expiry monitor: not_after unreadable"
            );
            return;
        }
    };
    let not_before = match cert.not_before() {
        Ok(time) => time,
        Err(error) => {
            error!(
                target: log_fields::TARGET_PLUGIN,
                source = log_fields::SOURCE_PLUGIN,
                plugin_type = "opcua-server",
                app_id,
                %error,
                "OPC UA Server expiry monitor: not_before unreadable"
            );
            return;
        }
    };
    let now = Utc::now();
    let days_to_expiry = days_until_expiry(not_after, now);
    let thumbprint = match cert.thumbprint() {
        Ok(value) => value.as_hex_string(),
        Err(error) => {
            error!(
                target: log_fields::TARGET_PLUGIN,
                source = log_fields::SOURCE_PLUGIN,
                plugin_type = "opcua-server",
                app_id,
                %error,
                "OPC UA Server expiry monitor: certificate cannot be encoded"
            );
            return;
        }
    };

    if now < not_before {
        error!(
            target: log_fields::TARGET_PLUGIN,
            source = log_fields::SOURCE_PLUGIN,
            plugin_type = "opcua-server",
            app_id,
            application_uri = %application_uri,
            thumbprint = %thumbprint,
            %not_before,
            "OPC UA Server certificate is not yet valid; operator attention required"
        );
    } else if now >= not_after {
        error!(
            target: log_fields::TARGET_PLUGIN,
            source = log_fields::SOURCE_PLUGIN,
            plugin_type = "opcua-server",
            app_id = app_id,
            application_uri = %application_uri,
            thumbprint = %thumbprint,
            not_after = %not_after,
            days_to_expiry,
            "OPC UA Server certificate has EXPIRED; \
             operator renewal is required"
        );
    } else if days_to_expiry <= CERT_CRITICAL_EXPIRY_DAYS {
        error!(
            target: log_fields::TARGET_PLUGIN,
            source = log_fields::SOURCE_PLUGIN,
            plugin_type = "opcua-server",
            app_id = app_id,
            application_uri = %application_uri,
            thumbprint = %thumbprint,
            not_after = %not_after,
            days_to_expiry,
            "OPC UA Server certificate critically close to expiry; \
             operator renewal is required before it expires"
        );
    } else if days_to_expiry <= warn_days as i64 {
        warn!(
            target: log_fields::TARGET_PLUGIN,
            source = log_fields::SOURCE_PLUGIN,
            plugin_type = "opcua-server",
            app_id = app_id,
            application_uri = %application_uri,
            thumbprint = %thumbprint,
            not_after = %not_after,
            days_to_expiry,
            "OPC UA Server certificate approaching expiry"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::parse_advertised_endpoint;
    use base64::Engine as _;
    use std::{
        sync::atomic::{AtomicU64, Ordering},
        time::{SystemTime, UNIX_EPOCH},
    };

    /// Public DER profile limit exercised through the canonical native store reader.
    const MAX_DER_BYTES: usize = 64 * 1024;

    fn fixture_budget() -> ByteBudget {
        {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(
                root.checked_add(opcua_types::ContextOwned::DEFAULT_ALLOCATION_BYTES)
                    .expect("test quota total"),
            )
            .expect("test budget admission")
        }
    }

    static SEQ: AtomicU64 = AtomicU64::new(0);

    fn temp_dir(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let p = std::env::temp_dir().join(format!("ng-opcua-pki-{label}-{nanos}-{seq}"));
        fs::create_dir_all(&p).unwrap();
        p
    }

    fn endpoint(raw: &str) -> EndpointAddr {
        parse_advertised_endpoint(raw).unwrap()
    }

    #[test]
    fn cert_intent_hash_is_order_insensitive() {
        let advertised = vec![
            endpoint("opc.tcp://gateway.local:4840/"),
            endpoint("opc.tcp://192.168.1.10:4840/"),
        ];

        let a = CertIntent::new("urn:ng:opcua-server", &advertised);
        let b = CertIntent::new(
            "urn:ng:opcua-server",
            &[
                endpoint("opc.tcp://192.168.1.10:4840/"),
                endpoint("opc.tcp://gateway.local:4840/"),
            ],
        );
        assert_eq!(a.hash(), b.hash());
    }

    #[test]
    fn cert_intent_hash_changes_on_uri_change() {
        let endpoints = vec![endpoint("opc.tcp://gateway.local:4840/")];
        let a = CertIntent::new("urn:ng:opcua-server", &endpoints);
        let b = CertIntent::new("urn:ng:opcua-server:v2", &endpoints);
        assert_ne!(a.hash(), b.hash());
    }

    #[test]
    fn cert_intent_hash_changes_on_advertised_host_change() {
        let a = CertIntent::new(
            "urn:ng:opcua-server",
            &[endpoint("opc.tcp://gateway.local:4840/")],
        );
        let b = CertIntent::new(
            "urn:ng:opcua-server",
            &[endpoint("opc.tcp://gateway.lan:4840/")],
        );
        assert_ne!(a.hash(), b.hash());
    }

    #[test]
    fn cert_intent_san_addresses_includes_loopback() {
        let endpoints = vec![endpoint("opc.tcp://192.168.1.10:4840/")];
        let intent = CertIntent::new("urn:ng:opcua-server", &endpoints);
        let addrs = intent.san_addresses();
        assert!(addrs.contains(&"192.168.1.10".to_string()));
        assert!(addrs.contains(&"localhost".to_string()));
        assert!(addrs.contains(&"127.0.0.1".to_string()));
        assert!(addrs.contains(&"::1".to_string()));
    }

    #[test]
    fn cert_intent_san_addresses_dedupes_case_insensitive() {
        let endpoints = vec![
            endpoint("opc.tcp://Gateway.Local:4840/"),
            endpoint("opc.tcp://gateway.LOCAL:4841/"),
        ];
        let intent = CertIntent::new("urn:ng", &endpoints);
        let addrs = intent.san_addresses();
        // Both inputs are the same host (case-insensitive), so SAN list
        // must include exactly one of them, not both.
        let count = addrs
            .iter()
            .filter(|a| a.eq_ignore_ascii_case("Gateway.Local"))
            .count();
        assert_eq!(count, 1, "duplicate hostnames should be collapsed");
    }

    #[test]
    fn split_hosts_and_ips_categorises_correctly() {
        let (h, i) = split_hosts_and_ips(&[
            "gateway.local".to_string(),
            "192.168.1.10".to_string(),
            "::1".to_string(),
            "fe80::1".to_string(),
            "localhost".to_string(),
        ]);
        assert!(h.contains(&"gateway.local".to_string()));
        assert!(h.contains(&"localhost".to_string()));
        assert!(i.contains(&"192.168.1.10".to_string()));
        assert!(i.contains(&"::1".to_string()));
        assert!(i.contains(&"fe80::1".to_string()));
    }

    #[test]
    fn reconcile_returns_generate_first_when_empty() {
        let dir = temp_dir("first");
        let intent = CertIntent::new(
            "urn:ng:opcua-server",
            &[endpoint("opc.tcp://gateway.local:4840/")],
        );
        let decision = reconcile(&dir, &intent, &fixture_budget()).unwrap();
        assert!(matches!(decision, ReconcileDecision::GenerateFirst));
    }

    #[test]
    fn reconcile_keep_existing_after_generate() {
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(
                root.checked_add(opcua_types::ContextOwned::DEFAULT_ALLOCATION_BYTES)
                    .expect("test quota total"),
            )
            .expect("test budget admission")
        };
        let dir = temp_dir("keep");
        let intent = CertIntent::new(
            "urn:ng:opcua-server",
            &[endpoint("opc.tcp://gateway.local:4840/")],
        );
        let _ = generate_and_persist(&dir, "ng-gateway-test", TEST_PRODUCT_URI, &intent, &budget)
            .unwrap();
        let decision = reconcile(&dir, &intent, &fixture_budget()).unwrap();
        assert!(matches!(decision, ReconcileDecision::KeepExisting { .. }));
    }

    #[test]
    fn on_disk_certificate_rejects_trailing_data_and_oversized_files(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(
                root.checked_add(opcua_types::ContextOwned::DEFAULT_ALLOCATION_BYTES)
                    .expect("test quota total"),
            )
            .expect("test budget admission")
        };
        let dir = temp_dir("invalid-der");
        let intent = CertIntent::new(
            "urn:ng:opcua-server",
            &[endpoint("opc.tcp://gateway.local:4840/")],
        );
        generate_and_persist(&dir, "NG-Gateway", TEST_PRODUCT_URI, &intent, &budget)?;
        let cert_path = dir.join(CERT_REL_PATH);
        let mut bytes = fs::read(&cert_path)?;
        bytes.extend_from_slice(b"trailing-data");
        fs::write(&cert_path, bytes)?;
        assert!(load_cert(&dir, &fixture_budget()).is_err());

        fs::write(&cert_path, vec![0; MAX_DER_BYTES + 1])?;
        assert!(load_cert(&dir, &fixture_budget()).is_err());
        Ok(())
    }

    #[test]
    fn reconcile_drift_when_intent_changes() {
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(
                root.checked_add(opcua_types::ContextOwned::DEFAULT_ALLOCATION_BYTES)
                    .expect("test quota total"),
            )
            .expect("test budget admission")
        };
        let dir = temp_dir("drift");
        let intent_a = CertIntent::new(
            "urn:ng:opcua-server",
            &[endpoint("opc.tcp://gateway.local:4840/")],
        );
        let _ = generate_and_persist(
            &dir,
            "ng-gateway-test",
            TEST_PRODUCT_URI,
            &intent_a,
            &budget,
        )
        .unwrap();
        let intent_b = CertIntent::new(
            "urn:ng:opcua-server:v2", // application_uri changed -> drift
            &[endpoint("opc.tcp://gateway.local:4840/")],
        );
        assert!(reconcile(&dir, &intent_b, &fixture_budget()).is_err());
        assert!(dir.join(CERT_REL_PATH).exists());
    }

    #[test]
    fn existing_mismatched_key_is_refused_without_rewriting_identity_and_can_recover(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let other = tempfile::tempdir()?;
        let budget = fixture_budget();
        let intent = CertIntent::new(
            "urn:ng:opcua-server:keypair",
            &[endpoint("opc.tcp://gateway.local:4840/")],
        );
        let original = prepare_for_runtime(
            directory.path(),
            "NG-Gateway",
            TEST_PRODUCT_URI,
            &intent,
            30,
            1,
            &budget,
        )?;
        generate_and_persist(
            other.path(),
            "Other Gateway",
            TEST_PRODUCT_URI,
            &intent,
            &budget,
        )?;
        let private = directory.path().join(PKEY_REL_PATH);
        let saved = directory.path().join("private/original.key");
        fs::copy(&private, &saved)?;
        fs::copy(other.path().join(PKEY_REL_PATH), &private)?;
        let cert_before = fs::read(directory.path().join(CERT_REL_PATH))?;
        let key_time = fs::metadata(&private)?.modified()?;
        let baseline = budget.used_bytes();
        let rejected = prepare_for_runtime(
            directory.path(),
            "NG-Gateway",
            TEST_PRODUCT_URI,
            &intent,
            30,
            1,
            &budget,
        );
        assert!(
            matches!(rejected, Err(NorthwardError::ConfigurationError { message })
            if message == "server certificate and private key do not match")
        );
        assert_eq!(budget.used_bytes(), baseline);
        assert_eq!(fs::read(directory.path().join(CERT_REL_PATH))?, cert_before);
        assert_eq!(fs::metadata(&private)?.modified()?, key_time);
        fs::copy(saved, private)?;
        let restored = prepare_for_runtime(
            directory.path(),
            "NG-Gateway",
            TEST_PRODUCT_URI,
            &intent,
            30,
            1,
            &budget,
        )?;
        assert_eq!(original.sha256, restored.sha256);
        assert_eq!(budget.used_bytes(), baseline);
        Ok(())
    }

    #[test]
    fn missing_pair_with_retained_witness_never_generates_a_new_identity(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let budget = fixture_budget();
        let intent = CertIntent::new(
            "urn:ng:opcua-server:retained-witness",
            &[endpoint("opc.tcp://gateway.local:4840/")],
        );
        prepare_for_runtime(
            directory.path(),
            "NG-Gateway",
            TEST_PRODUCT_URI,
            &intent,
            30,
            1,
            &budget,
        )?;
        let witness = fs::read(directory.path().join(INTENT_REL_PATH))?;
        fs::remove_file(directory.path().join(CERT_REL_PATH))?;
        fs::remove_file(directory.path().join(PKEY_REL_PATH))?;
        let baseline = budget.used_bytes();
        let rejected = prepare_for_runtime(
            directory.path(),
            "NG-Gateway",
            TEST_PRODUCT_URI,
            &intent,
            30,
            1,
            &budget,
        );
        assert!(
            matches!(rejected, Err(NorthwardError::ConfigurationError { message })
            if message.contains("initialization witness remains"))
        );
        assert!(!directory.path().join(CERT_REL_PATH).exists());
        assert!(!directory.path().join(PKEY_REL_PATH).exists());
        assert_eq!(fs::read(directory.path().join(INTENT_REL_PATH))?, witness);
        assert_eq!(budget.used_bytes(), baseline);
        Ok(())
    }

    #[test]
    fn restart_never_rotates_a_customer_trusted_identity_on_warning_or_partial_disk_state(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(
                root.checked_add(opcua_types::ContextOwned::DEFAULT_ALLOCATION_BYTES)
                    .expect("test quota total"),
            )
            .expect("test budget admission")
        };
        let dir = temp_dir("stable-identity");
        let intent = CertIntent::new(
            "urn:ng:opcua-server",
            &[endpoint("opc.tcp://gateway.local:4840/")],
        );
        let first = prepare_for_runtime(
            &dir,
            "NG-Gateway",
            TEST_PRODUCT_URI,
            &intent,
            366,
            1,
            &budget,
        )?;
        let original = fs::read(dir.join(CERT_REL_PATH))?;
        let restarted = prepare_for_runtime(
            &dir,
            "NG-Gateway",
            TEST_PRODUCT_URI,
            &intent,
            366,
            1,
            &budget,
        )?;
        assert_eq!(first.thumbprint_hex, restarted.thumbprint_hex);
        assert_eq!(original, fs::read(dir.join(CERT_REL_PATH))?);

        fs::remove_file(dir.join(PKEY_REL_PATH))?;
        assert!(prepare_for_runtime(
            &dir,
            "NG-Gateway",
            TEST_PRODUCT_URI,
            &intent,
            30,
            1,
            &budget
        )
        .is_err());
        assert_eq!(original, fs::read(dir.join(CERT_REL_PATH))?);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn generated_private_key_and_store_are_owner_only() -> Result<(), Box<dyn std::error::Error>> {
        use std::os::unix::fs::PermissionsExt;

        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(
                root.checked_add(opcua_types::ContextOwned::DEFAULT_ALLOCATION_BYTES)
                    .expect("test quota total"),
            )
            .expect("test budget admission")
        };
        let dir = temp_dir("private-permissions");
        let intent = CertIntent::new(
            "urn:ng:opcua-server",
            &[endpoint("opc.tcp://gateway.local:4840/")],
        );
        prepare_for_runtime(
            &dir,
            "NG-Gateway",
            TEST_PRODUCT_URI,
            &intent,
            30,
            1,
            &budget,
        )?;
        assert_eq!(fs::metadata(&dir)?.permissions().mode() & 0o777, 0o700);
        assert_eq!(
            fs::metadata(dir.join("private"))?.permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(
            fs::metadata(dir.join(PKEY_REL_PATH))?.permissions().mode() & 0o777,
            0o600
        );
        Ok(())
    }

    #[test]
    fn cert_summary_classifies_health() {
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(
                root.checked_add(opcua_types::ContextOwned::DEFAULT_ALLOCATION_BYTES)
                    .expect("test quota total"),
            )
            .expect("test budget admission")
        };
        let dir = temp_dir("summary");
        let intent = CertIntent::new(
            "urn:ng:opcua-server",
            &[
                endpoint("opc.tcp://gateway.local:4840/"),
                endpoint("opc.tcp://192.168.1.10:4840/"),
            ],
        );
        let cert =
            generate_and_persist(&dir, "ng-gateway-test", TEST_PRODUCT_URI, &intent, &budget)
                .unwrap();
        let summary = CertSummary::build(&cert, &intent, 30).unwrap();
        assert_eq!(summary.health, "healthy");
        assert_eq!(summary.san_uri, "urn:ng:opcua-server");
        assert!(summary.san_hostnames.contains(&"gateway.local".to_string()));
        assert!(summary.san_ips.contains(&"192.168.1.10".to_string()));
        assert!(summary.san_ips.contains(&"127.0.0.1".to_string()));
        assert!(summary.san_ips.contains(&"::1".to_string()));
        assert!(!summary.thumbprint_hex.is_empty());

        let wrong_intent = CertIntent::new(
            "urn:ng:opcua-server",
            &[endpoint("opc.tcp://unlisted.example:4840/")],
        );
        assert!(CertSummary::build(&cert, &wrong_intent, 30).is_err());
    }

    #[test]
    fn expiry_under_one_day_ago_is_already_expired() {
        let now = Utc::now();
        assert_eq!(
            days_until_expiry(now - chrono::Duration::seconds(1), now),
            -1
        );
        assert_eq!(days_until_expiry(now + chrono::Duration::hours(1), now), 0);
        assert_eq!(
            health_at(
                now + chrono::Duration::hours(1),
                now + chrono::Duration::days(2),
                now,
                30
            )
            .1,
            "not_yet_valid"
        );
        assert_eq!(
            health_at(
                now - chrono::Duration::days(2),
                now - chrono::Duration::seconds(1),
                now,
                30
            )
            .1,
            "expired"
        );
    }

    #[test]
    fn public_export_matches_active_certificate_and_rejects_disk_replacement(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(
                root.checked_add(opcua_types::ContextOwned::DEFAULT_ALLOCATION_BYTES)
                    .expect("test quota total"),
            )
            .expect("test budget admission")
        };
        let dir = temp_dir("public-export");
        let intent = CertIntent::new(
            "urn:ng:opcua-server",
            &[endpoint("opc.tcp://gateway.local:4840/")],
        );
        let summary = prepare_for_runtime(
            &dir,
            "NG-Gateway",
            TEST_PRODUCT_URI,
            &intent,
            30,
            1,
            &budget,
        )?;
        let exported = read_public_certificate(&dir, &summary, 30, &budget)?;
        let der = base64::engine::general_purpose::STANDARD.decode(&exported.der_base64)?;
        assert_eq!(der, fs::read(dir.join(CERT_REL_PATH))?);
        assert_eq!(
            exported.sha256_hex,
            hex::encode(Sha256::digest(der.as_slice()))
        );
        assert_eq!(exported.summary.thumbprint_hex, summary.thumbprint_hex);
        assert!(!String::from_utf8_lossy(&der).contains("PRIVATE KEY"));

        fs::write(dir.join(CERT_REL_PATH), b"replaced outside the owner")?;
        assert!(read_public_certificate(&dir, &summary, 30, &budget).is_err());
        Ok(())
    }
    /// Original-domain refusal and a wrong SHA256 binding preserve the active disk identity.
    #[test]
    fn public_certificate_export_keeps_original_quota_and_exact_active_digest(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let budget = fixture_budget();
        let directory = tempfile::tempdir()?;
        let intent = CertIntent::new(
            "urn:ng:opcua-server",
            &[endpoint("opc.tcp://gateway.local:4840/")],
        );
        let active = prepare_for_runtime(
            directory.path(),
            "NG-Gateway",
            TEST_PRODUCT_URI,
            &intent,
            30,
            1,
            &budget,
        )?;
        let baseline = budget.used_bytes();
        let exhausted = budget
            .reserve(budget.limit() - baseline)
            .ok_or("reserve original certificate domain")?;
        assert!(matches!(
            read_public_certificate(directory.path(), &active, 30, &budget),
            Err(NorthwardError::ResourceExhausted { .. })
        ));
        assert_eq!(budget.used_bytes(), budget.limit());
        drop(exhausted);
        let response = read_public_certificate(directory.path(), &active, 30, &budget)?;
        assert!(budget.used_bytes() > baseline + response.der_base64.len());
        drop(response);
        assert_eq!(budget.used_bytes(), baseline);
        let mut wrong = active.clone();
        wrong.sha256[0] ^= 1;
        assert_eq!(wrong.thumbprint_hex, active.thumbprint_hex);
        assert!(matches!(
            read_public_certificate(directory.path(), &wrong, 30, &budget),
            Err(NorthwardError::ConfigurationError { .. })
        ));
        let recovered = read_public_certificate(directory.path(), &active, 30, &budget)?;
        assert_eq!(recovered.sha256_hex, hex::encode(active.sha256));
        drop(recovered);
        assert_eq!(budget.used_bytes(), baseline);
        Ok(())
    }

    /// Public export uses the same nonblocking regular-file gate as native certificate stores.
    #[cfg(unix)]
    #[test]
    fn public_certificate_export_rejects_owned_fifo_without_a_background_reader(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let budget = fixture_budget();
        let directory = tempfile::tempdir()?;
        let intent = CertIntent::new(
            "urn:ng:opcua-server",
            &[endpoint("opc.tcp://gateway.local:4840/")],
        );
        let active = prepare_for_runtime(
            directory.path(),
            "NG-Gateway",
            TEST_PRODUCT_URI,
            &intent,
            30,
            1,
            &budget,
        )?;
        let path = directory.path().join(CERT_REL_PATH);
        let retained = directory.path().join("retained.der");
        std::fs::rename(&path, &retained)?;
        if !std::process::Command::new("mkfifo")
            .arg(&path)
            .status()?
            .success()
        {
            return Err("owned public certificate FIFO fixture creation failed".into());
        }
        assert!(matches!(
            read_public_certificate(directory.path(), &active, 30, &budget),
            Err(NorthwardError::ConfigurationError { .. })
        ));
        std::fs::remove_file(&path)?;
        std::fs::rename(&retained, &path)?;
        let recovered = read_public_certificate(directory.path(), &active, 30, &budget)?;
        assert_eq!(recovered.sha256_hex, hex::encode(active.sha256));
        Ok(())
    }
}
