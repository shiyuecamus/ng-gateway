//! Default server trust acquisition within the supervised TLS preparation worker.

use super::{
    admission, certificates, check, invalid, material_length, open_material, read_material_bytes,
    CertificateDer, DataLease, TransportSettings,
};
#[cfg(windows)]
use schannel::{cert_context::ValidUses, cert_store::CertStore};
#[cfg(target_os = "macos")]
use security_framework::trust_settings::{Domain, TrustSettings, TrustSettingsForCertificate};
use std::{collections::HashMap, env, fs, io, path::Path, sync::atomic::AtomicBool};
#[cfg(unix)]
use std::{collections::HashSet, os::unix::fs::MetadataExt};

/// Prefer the process trust override when either environment variable is present.
pub(super) fn load(
    settings: &TransportSettings,
    receiving: &DataLease,
    cancel: &AtomicBool,
    stop: &AtomicBool,
) -> io::Result<Vec<CertificateDer<'static>>> {
    check(cancel, stop)?;
    receiving.grow(
        settings
            .max_material_bytes
            .checked_mul(16)
            .ok_or_else(admission)?,
    )?;
    let file = env::var_os("SSL_CERT_FILE");
    let dirs = env::var_os("SSL_CERT_DIR");
    let mut files = TrustFiles {
        roots: TrustRoots {
            settings,
            seen: HashMap::new(),
            der_bytes: 0,
        },
        remaining_encoded_bytes: settings.max_material_bytes,
        cancel,
        stop,
        #[cfg(unix)]
        seen_files: HashSet::new(),
    };
    if file.is_some() || dirs.is_some() {
        if let Some(file) = file {
            files.read_file(Path::new(&file))?;
        }
        if let Some(dirs) = dirs {
            for dir in env::split_paths(&dirs) {
                files.read_directory(&dir)?;
            }
        }
        files.roots.into_certificates()
    } else {
        load_system(files)
    }
}

/// Bounded admission for regular-file sources selected by platform or operator.
struct TrustFiles<'a> {
    roots: TrustRoots<'a>,
    remaining_encoded_bytes: usize,
    cancel: &'a AtomicBool,
    stop: &'a AtomicBool,
    #[cfg(unix)]
    seen_files: HashSet<(u64, u64)>,
}

impl TrustFiles<'_> {
    fn read_file(&mut self, path: &Path) -> io::Result<()> {
        check(self.cancel, self.stop)?;
        let input = open_material(path)?;
        let metadata = input.metadata()?;
        #[cfg(unix)]
        let identity = (metadata.dev(), metadata.ino());
        #[cfg(unix)]
        if self.seen_files.contains(&identity) {
            return Ok(());
        }
        let length = material_length(&metadata, self.remaining_encoded_bytes)?;
        self.remaining_encoded_bytes -= length;
        #[cfg(unix)]
        {
            self.seen_files.try_reserve(1).map_err(|_| admission())?;
            self.seen_files.insert(identity);
        }
        let mut material = read_material_bytes(input, length, self.cancel, self.stop)?;
        mask_bundle_comments(&mut material);
        let settings = self.roots.settings;
        for certificate in certificates(&material, settings, settings.max_certificates)? {
            check(self.cancel, self.stop)?;
            self.roots.record(certificate, true)?;
        }
        Ok(())
    }

    fn read_directory(&mut self, dir: &Path) -> io::Result<()> {
        check(self.cancel, self.stop)?;
        for entry in fs::read_dir(dir)? {
            check(self.cancel, self.stop)?;
            let path = entry?.path();
            // OpenSSL CA directories commonly contain rehash links and subdirectories.
            match path.metadata() {
                Ok(metadata) if metadata.is_file() => self.read_file(&path)?,
                Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
                _ => (),
            }
        }
        Ok(())
    }
}

/// Keep the first trust decision for each DER identity and bound the retained set.
struct TrustRoots<'a> {
    settings: &'a TransportSettings,
    seen: HashMap<CertificateDer<'static>, bool>,
    der_bytes: usize,
}

impl TrustRoots<'_> {
    fn record(&mut self, certificate: CertificateDer<'static>, trusted: bool) -> io::Result<()> {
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

    fn into_certificates(self) -> io::Result<Vec<CertificateDer<'static>>> {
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

/// Probe the regular OpenSSL sources, then use the same file reader as process overrides.
#[cfg(all(unix, not(target_os = "macos")))]
fn load_system(mut files: TrustFiles<'_>) -> io::Result<Vec<CertificateDer<'static>>> {
    let paths = openssl_probe::probe();
    if let Some(file) = paths.cert_file {
        files.read_file(&file)?;
    }
    if let Some(dir) = paths.cert_dir {
        files.read_directory(&dir)?;
    }
    files.roots.into_certificates()
}

/// Respect User, Admin and System precedence for the native TLS trust decisions.
#[cfg(target_os = "macos")]
fn load_system(mut files: TrustFiles<'_>) -> io::Result<Vec<CertificateDer<'static>>> {
    for domain in [Domain::User, Domain::Admin, Domain::System] {
        check(files.cancel, files.stop)?;
        let settings = TrustSettings::new(domain);
        for cert in settings.iter().map_err(io::Error::other)? {
            check(files.cancel, files.stop)?;
            let decision = settings
                .tls_trust_settings_for_certificate(&cert)
                .map_err(io::Error::other)?;
            let trusted = matches!(
                decision,
                None | Some(
                    TrustSettingsForCertificate::TrustRoot
                        | TrustSettingsForCertificate::TrustAsRoot
                )
            );
            files
                .roots
                .record(CertificateDer::from(cert.to_der()), trusted)?;
        }
    }
    files.roots.into_certificates()
}

/// Use time-valid server-auth roots from the current user's native ROOT store.
#[cfg(windows)]
fn load_system(files: TrustFiles<'_>) -> io::Result<Vec<CertificateDer<'static>>> {
    let store = CertStore::open_current_user("ROOT")?;
    let limits = files.roots.settings;
    let mut certificates = Vec::new();
    let mut der_bytes = 0usize;
    for cert in store.certs() {
        check(files.cancel, files.stop)?;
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
