//! Default server trust acquisition within the supervised TLS preparation worker.

use super::{admission, check, invalid, CertificateDer, DataLease, TransportSettings};
#[cfg(all(unix, not(target_os = "macos")))]
use super::{certificates, material_length, open_material, read_material_bytes};
#[cfg(windows)]
use schannel::{cert_context::ValidUses, cert_store::CertStore};
#[cfg(target_os = "macos")]
use security_framework::trust_settings::{Domain, TrustSettings, TrustSettingsForCertificate};
#[cfg(not(windows))]
use std::collections::HashMap;
#[cfg(target_os = "macos")]
use std::io::Error as IoError;
#[cfg(all(unix, not(target_os = "macos")))]
use std::{
    collections::HashSet, fs, io::ErrorKind as StdErrorKind, os::unix::fs::MetadataExt, path::Path,
};
use std::{io::Result as StdResult, sync::atomic::AtomicBool};

/// Load the platform trust store without consulting process environment overrides.
pub(super) fn load_platform(
    settings: &TransportSettings,
    receiving: &DataLease,
    cancel: &AtomicBool,
    stop: &AtomicBool,
) -> StdResult<Vec<CertificateDer<'static>>> {
    check(cancel, stop)?;
    receiving.grow(
        settings
            .max_material_bytes
            .checked_mul(16)
            .ok_or_else(admission)?,
    )?;
    load_system(settings, cancel, stop)
}

/// Bounded admission for the Unix system CA bundle and rehash directory.
#[cfg(all(unix, not(target_os = "macos")))]
struct TrustFiles<'a> {
    roots: TrustRoots<'a>,
    remaining_encoded_bytes: usize,
    cancel: &'a AtomicBool,
    stop: &'a AtomicBool,
    seen_files: HashSet<(u64, u64)>,
}

#[cfg(all(unix, not(target_os = "macos")))]
impl TrustFiles<'_> {
    fn read_file(&mut self, path: &Path) -> StdResult<()> {
        check(self.cancel, self.stop)?;
        let input = open_material(path)?;
        let metadata = input.metadata()?;
        let identity = (metadata.dev(), metadata.ino());
        if self.seen_files.contains(&identity) {
            return Ok(());
        }
        let length = material_length(&metadata, self.remaining_encoded_bytes)?;
        self.remaining_encoded_bytes -= length;
        self.seen_files.try_reserve(1).map_err(|_| admission())?;
        self.seen_files.insert(identity);
        let mut material = read_material_bytes(input, length, self.cancel, self.stop)?;
        mask_bundle_comments(&mut material);
        let settings = self.roots.settings;
        for certificate in certificates(&material, settings, settings.max_certificates)? {
            check(self.cancel, self.stop)?;
            self.roots.record(certificate, true)?;
        }
        Ok(())
    }

    fn read_directory(&mut self, dir: &Path) -> StdResult<()> {
        check(self.cancel, self.stop)?;
        for entry in fs::read_dir(dir)? {
            check(self.cancel, self.stop)?;
            let path = entry?.path();
            // OpenSSL CA directories commonly contain rehash links and subdirectories.
            match path.metadata() {
                Ok(metadata) if metadata.is_file() => self.read_file(&path)?,
                Err(error) if error.kind() != StdErrorKind::NotFound => return Err(error),
                _ => (),
            }
        }
        Ok(())
    }
}

/// Keep the first trust decision for each DER identity and bound the retained set.
#[cfg(not(windows))]
struct TrustRoots<'a> {
    settings: &'a TransportSettings,
    seen: HashMap<CertificateDer<'static>, bool>,
    der_bytes: usize,
}

#[cfg(not(windows))]
impl<'a> TrustRoots<'a> {
    /// Start an empty root set under the app material limits.
    fn new(settings: &'a TransportSettings) -> Self {
        Self {
            settings,
            seen: HashMap::new(),
            der_bytes: 0,
        }
    }

    fn record(&mut self, certificate: CertificateDer<'static>, trusted: bool) -> StdResult<()> {
        if self.seen.contains_key(&certificate) {
            return Ok(());
        }
        if self.seen.len() == self.settings.max_certificates {
            return Err(invalid("platform TLS trust count exceeds configured limit"));
        }
        let bytes = self
            .der_bytes
            .checked_add(certificate.len())
            .ok_or_else(admission)?;
        if bytes > self.settings.max_material_bytes {
            return Err(invalid("platform TLS trust bytes exceed configured limit"));
        }
        self.seen.try_reserve(1).map_err(|_| admission())?;
        self.seen.insert(certificate, trusted);
        self.der_bytes = bytes;
        Ok(())
    }

    fn into_certificates(self) -> StdResult<Vec<CertificateDer<'static>>> {
        let mut certificates = Vec::new();
        certificates
            .try_reserve_exact(self.seen.len())
            .map_err(|_| admission())?;
        certificates.extend(
            self.seen
                .into_iter()
                .filter_map(|(cert, trusted)| trusted.then_some(cert)),
        );
        certificates.sort_unstable_by(|left, right| left.as_ref().cmp(right.as_ref()));
        Ok(certificates)
    }
}

/// Treat the identifying comments in OpenSSL-compatible trust bundles as whitespace.
/// Keep comment-like text inside a certificate for the strict decoder to reject.
#[cfg(all(unix, not(target_os = "macos")))]
fn mask_bundle_comments(input: &mut [u8]) {
    let mut in_certificate = false;
    for line in input.split_inclusive_mut(|byte| matches!(byte, b'\r' | b'\n')) {
        match line.trim_ascii() {
            b"-----BEGIN CERTIFICATE-----" => in_certificate = true,
            b"-----END CERTIFICATE-----" => in_certificate = false,
            [b'#', ..] if !in_certificate => line.fill(b' '),
            _ => (),
        }
    }
}

/// Use the first system CA bundle, or its certificate directory on bundle-less systems.
#[cfg(all(unix, not(target_os = "macos")))]
fn load_system(
    settings: &TransportSettings,
    cancel: &AtomicBool,
    stop: &AtomicBool,
) -> StdResult<Vec<CertificateDer<'static>>> {
    const BUNDLE_NAMES: &[&str] = &[
        "cert.pem",
        "certs.pem",
        "ca-bundle.pem",
        "cacert.pem",
        "ca-certificates.crt",
        "certs/ca-certificates.crt",
        "certs/ca-root-nss.crt",
        "certs/ca-bundle.crt",
        "CARootCertificates.pem",
        "tls-ca-bundle.pem",
    ];
    let mut files = TrustFiles {
        roots: TrustRoots::new(settings),
        remaining_encoded_bytes: settings.max_material_bytes,
        cancel,
        stop,
        seen_files: HashSet::new(),
    };
    let mut certificates = None;
    // The distribution bundle already contains its TLS trust set. Its rehash directory
    // may also contain OpenSSL auxiliary-trust files that the PEM decoder cannot use.
    for candidate in openssl_probe::candidate_cert_dirs() {
        check(files.cancel, files.stop)?;
        if let Some(bundle) = BUNDLE_NAMES
            .iter()
            .map(|name| candidate.join(name))
            .find(|path| path.exists())
        {
            files.read_file(&bundle)?;
            return files.roots.into_certificates();
        }
        if certificates.is_none() {
            let directory = candidate.join("certs");
            if directory.exists() {
                certificates = Some(directory);
            }
        }
    }
    if let Some(dir) = certificates {
        files.read_directory(&dir)?;
    }
    files.roots.into_certificates()
}

/// Respect User, Admin and System precedence for the native TLS trust decisions.
#[cfg(target_os = "macos")]
fn load_system(
    settings: &TransportSettings,
    cancel: &AtomicBool,
    stop: &AtomicBool,
) -> StdResult<Vec<CertificateDer<'static>>> {
    let mut roots = TrustRoots::new(settings);
    for domain in [Domain::User, Domain::Admin, Domain::System] {
        check(cancel, stop)?;
        let settings = TrustSettings::new(domain);
        for cert in settings.iter().map_err(IoError::other)? {
            check(cancel, stop)?;
            let decision = settings
                .tls_trust_settings_for_certificate(&cert)
                .map_err(IoError::other)?;
            let trusted = matches!(
                decision,
                None | Some(
                    TrustSettingsForCertificate::TrustRoot
                        | TrustSettingsForCertificate::TrustAsRoot
                )
            );
            roots.record(CertificateDer::from(cert.to_der()), trusted)?;
        }
    }
    roots.into_certificates()
}

/// Use time-valid server-auth roots from the current user's native ROOT store.
#[cfg(windows)]
fn load_system(
    limits: &TransportSettings,
    cancel: &AtomicBool,
    stop: &AtomicBool,
) -> StdResult<Vec<CertificateDer<'static>>> {
    let store = CertStore::open_current_user("ROOT")?;
    let mut certificates = Vec::new();
    let mut der_bytes = 0usize;
    for cert in store.certs() {
        check(cancel, stop)?;
        let server_auth = match cert.valid_uses()? {
            ValidUses::All => true,
            ValidUses::Oids(oids) => oids.iter().any(|oid| oid == "1.3.6.1.5.5.7.3.1"),
        };
        if server_auth && cert.is_time_valid()? {
            let bytes = cert.to_der();
            if certificates.len() == limits.max_certificates {
                return Err(invalid("platform TLS trust count exceeds configured limit"));
            }
            der_bytes = der_bytes.checked_add(bytes.len()).ok_or_else(admission)?;
            if der_bytes > limits.max_material_bytes {
                return Err(invalid("platform TLS trust bytes exceed configured limit"));
            }
            let mut der = Vec::new();
            der.try_reserve_exact(bytes.len())
                .map_err(|_| admission())?;
            der.extend_from_slice(bytes);
            certificates.try_reserve(1).map_err(|_| admission())?;
            certificates.push(CertificateDer::from(der));
        }
    }
    // Native iteration order participates in the existing provisioning fingerprint.
    Ok(certificates)
}
