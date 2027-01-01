// OPCUA for Rust
// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2017-2024 Adam Lock

//! The certificate store holds and retrieves private keys and certificates from disk. It is responsible
//! for checking certificates supplied by the remote end to see if they are valid and trusted or not.
mod validation;
use ng_gateway_runtime::admission::ByteBudget;
use opcua_types::admission::{DecodeScope, Decoded};
use zeroize::Zeroizing;

use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
#[cfg(unix)]
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use tempfile::NamedTempFile;

use tracing::{error, info};

use opcua_types::{status_code::StatusCode, Error};

use crate::rsa_key::PrivateKey;

use super::{
    security_policy::SecurityPolicy,
    x509::{X509Data, X509},
};

/// Default path to the applications own certificate
const OWN_CERTIFICATE_PATH: &str = "own/cert.der";
/// Default path to the applications own private key
const OWN_PRIVATE_KEY_PATH: &str = "private/private.pem";
/// The directory holding trusted certificates
const TRUSTED_CERTS_DIR: &str = "trusted";
/// The directory holding rejected certificates
const REJECTED_CERTS_DIR: &str = "rejected";

/// The certificate store manages the storage of a server/client's own certificate & private key
/// and the trust / rejection of certificates from the other end.
pub struct CertificateStore {
    allocation_budget: ByteBudget,
    /// Path to the applications own certificate
    own_certificate_path: PathBuf,
    /// Path to the applications own private key
    own_private_key_path: PathBuf,
    /// Path to the certificate store on disk
    pub(crate) pki_path: PathBuf,
    /// Timestamps of the cert are normally checked on the cert to ensure it cannot be used before
    /// or after its limits, but this check can be disabled.
    check_time: bool,
    /// This option lets you skip additional certificate validations (e.g. hostname, application
    /// uri and the not before / after values). Certificates are always checked to see if they are
    /// trusted and have a valid key length.
    skip_verify_certs: bool,
    /// Ordinarily an unknown cert will be dropped into the rejected folder, but it can be dropped
    /// into the trusted folder if this flag is set. Certs in the trusted folder must still pass
    /// validity checks.
    trust_unknown_certs: bool,
}

impl CertificateStore {
    /// Sets up the certificate store to the specified PKI directory.
    /// It is a bad idea to have more than one running instance pointing to the same path
    /// location on disk.
    pub fn new(pki_path: &Path, allocation_budget: ByteBudget) -> CertificateStore {
        CertificateStore {
            allocation_budget,
            own_certificate_path: PathBuf::from(OWN_CERTIFICATE_PATH),
            own_private_key_path: PathBuf::from(OWN_PRIVATE_KEY_PATH),
            pki_path: pki_path.to_path_buf(),
            check_time: true,
            skip_verify_certs: false,
            trust_unknown_certs: false,
        }
    }

    /// Create a new certificate store with application certificate from the given
    /// `cert_path`.
    pub fn new_with_x509_data<X>(
        pki_path: &Path,
        overwrite: bool,
        cert_path: Option<&Path>,
        pkey_path: Option<&Path>,
        x509_data: Option<X>,
        allocation_budget: ByteBudget,
    ) -> (CertificateStore, Option<X509>, Option<PrivateKey>)
    where
        X: Into<X509Data>,
    {
        let mut certificate_store = CertificateStore::new(pki_path, allocation_budget);
        if let (Some(cert_path), Some(pkey_path)) = (cert_path, pkey_path) {
            certificate_store.own_certificate_path = cert_path.to_path_buf();
            certificate_store.own_private_key_path = pkey_path.to_path_buf();
        }
        let (cert, pkey) = if certificate_store.ensure_pki_path().is_err() {
            error!("Folder for storing certificates cannot be examined so server has no application instance certificate or private key.");
            (None, None)
        } else {
            let cert = certificate_store.read_own_cert();
            let pkey = certificate_store.read_own_private_key();
            match (cert, pkey, x509_data) {
                (Ok(cert), Ok(pkey), _) if cert.matches_private_key(&pkey) => {
                    (Some(cert), Some(pkey))
                }
                (Ok(_), Ok(_), _) => {
                    error!("Application certificate and private key do not match; identity remains unavailable");
                    (None, None)
                }
                (_, _, Some(x509_data)) => {
                    info!("Creating sample application instance certificate and private key");
                    let x509_data = x509_data.into();
                    let result = certificate_store
                        .create_and_store_application_instance_cert(&x509_data, overwrite);
                    match result {
                        Ok((cert, pkey)) => (Some(cert), Some(pkey)),
                        Err(err) => {
                            error!("Certificate creation failed, error = {}", err);
                            (None, None)
                        }
                    }
                }
                (Err(e1), Err(e2), _) => {
                    error!("Failed to get cert and private key: {e1}, {e2}");
                    (None, None)
                }
                (Err(e), _, _) => {
                    error!("Failed to get certificate: {e}");
                    (None, None)
                }
                (_, Err(e), _) => {
                    error!("Failed to get private key: {e}");
                    (None, None)
                }
            }
        };
        (certificate_store, cert, pkey)
    }

    /// Set `skip_verify_certs` to not verify incoming certificates.
    pub fn set_skip_verify_certs(&mut self, skip_verify_certs: bool) {
        self.skip_verify_certs = skip_verify_certs;
    }

    /// Set `trust_unknown_certs` to automatically trust valid but
    /// untrusted certificates.
    pub fn set_trust_unknown_certs(&mut self, trust_unknown_certs: bool) {
        self.trust_unknown_certs = trust_unknown_certs;
    }

    /// Check expiration time of incoming certificates.
    pub fn set_check_time(&mut self, check_time: bool) {
        self.check_time = check_time;
    }

    /// Read bounded private material without erasing native admission failures.
    pub fn read_private_key(path: &Path, scope: DecodeScope) -> Result<PrivateKey, Error> {
        let invalid = |message| Error::new(StatusCode::BadCertificateInvalid, message);
        let metadata =
            fs::symlink_metadata(path).map_err(|_| invalid("Cannot inspect private key"))?;
        if !metadata.file_type().is_file() {
            return Err(invalid("Private key must be a regular file"));
        }
        let mut options = OpenOptions::new();
        options.read(true);
        #[cfg(unix)]
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
        let mut file = options
            .open(path)
            .map_err(|_| invalid("Cannot open private key"))?;
        let metadata = file
            .metadata()
            .map_err(|_| invalid("Cannot inspect private key"))?;
        if !metadata.is_file() {
            return Err(invalid("Private key must be a regular file"));
        }
        #[cfg(unix)]
        if metadata.permissions().mode() & 0o077 != 0 {
            return Err(invalid("Private key grants group or other access"));
        }
        let length = usize::try_from(metadata.len())
            .map_err(|_| invalid("Private key length exceeds admission"))?;
        if length == 0 || length > 16 * 1024 {
            return Err(invalid("Private key length exceeds admission"));
        }
        let temporary = scope.child()?;
        let mut bytes = Zeroizing::new(temporary.vector::<u8>(length)?);
        bytes.resize(length, 0);
        file.read_exact(&mut bytes)
            .map_err(|_| invalid("Cannot read complete private key"))?;
        if file
            .read(&mut [0u8; 1])
            .map_err(|_| invalid("Cannot inspect private key end"))?
            != 0
        {
            return Err(invalid("Private key changed during bounded read"));
        }
        let bytes = temporary.finish(bytes);
        PrivateKey::from_pem(&bytes, scope)
    }

    /// Reads the store's own certificate
    pub fn read_own_cert(&self) -> Result<X509, String> {
        CertificateStore::read_cert(
            &self.own_certificate_path(),
            DecodeScope::new(&self.allocation_budget),
        )
        .map_err(|e| {
            format!(
                "Cannot read cert from path {:?}: {e}",
                self.own_certificate_path()
            )
        })
    }

    /// Read the store's private key in its original allocation domain.
    pub fn read_own_private_key(&self) -> Result<PrivateKey, Error> {
        CertificateStore::read_private_key(
            &self.own_private_key_path(),
            DecodeScope::new(&self.allocation_budget),
        )
    }

    /// Create a certificate and key pair to the specified locations
    pub fn create_certificate_and_key(
        args: &X509Data,
        overwrite: bool,
        cert_path: &Path,
        pkey_path: &Path,
        scope: DecodeScope,
    ) -> Result<(X509, PrivateKey), String> {
        if !overwrite
            && (cert_path
                .try_exists()
                .map_err(|_| "Cannot inspect certificate path")?
                || pkey_path
                    .try_exists()
                    .map_err(|_| "Cannot inspect private-key path")?)
        {
            return Err("Certificate or private key already exists".into());
        }
        if cert_path == pkey_path {
            return Err("Certificate and private key require distinct paths".into());
        }
        let (cert, pkey) = X509::cert_and_pkey(args, scope).map_err(|error| error.to_string())?;

        let temporary = DecodeScope::new(pkey.allocation_budget());
        let der = pkey.pkcs8_der(&temporary).map_err(|e| e.to_string())?;
        let count = pem_rfc7468::encoded_len("PRIVATE KEY", pem_rfc7468::LineEnding::LF, &der)
            .map_err(|_| "Cannot size private key PEM")?;
        let mut pem = Zeroizing::new(temporary.vector::<u8>(count).map_err(|e| e.to_string())?);
        pem.resize(count, 0);
        let encoded =
            pem_rfc7468::encode("PRIVATE KEY", pem_rfc7468::LineEnding::LF, &der, &mut pem)
                .map_err(|_| "Cannot encode private key PEM")?;
        let certificate = cert.as_der();
        let staged_key = Self::stage_file(encoded.as_bytes(), pkey_path)?;
        let staged_certificate = Self::stage_file(certificate, cert_path)?;
        // First-install failures before publication leave both final paths untouched. Existing
        // identity rotation belongs to the host PKI generation owner, not this legacy store.
        if overwrite {
            staged_key
                .persist(pkey_path)
                .map_err(|_| "Cannot publish private key")?;
            staged_certificate
                .persist(cert_path)
                .map_err(|_| "Cannot publish certificate")?;
        } else {
            staged_key
                .persist_noclobber(pkey_path)
                .map_err(|_| "Cannot publish private key")?;
            if staged_certificate.persist_noclobber(cert_path).is_err() {
                // Only our just-created first-install key may be removed on publication failure.
                // A separately changed key is retained for explicit operator reconciliation.
                let current =
                    Self::read_private_key(pkey_path, DecodeScope::new(pkey.allocation_budget()));
                if current
                    .as_ref()
                    .is_ok_and(|current| cert.matches_private_key(current))
                {
                    fs::remove_file(pkey_path).map_err(|_| {
                        "Certificate publication failed and private-key rollback failed"
                    })?;
                }
                return Err("Cannot publish certificate".into());
            }
        }
        Ok((cert, pkey))
    }

    /// This function will use the supplied arguments to create an Application Instance Certificate
    /// consisting of a X509v3 certificate and public/private key pair. The cert (including pubkey)
    /// and private key will be written to disk under the pki path.
    pub fn create_and_store_application_instance_cert(
        &self,
        args: &X509Data,
        overwrite: bool,
    ) -> Result<(X509, PrivateKey), String> {
        CertificateStore::create_certificate_and_key(
            args,
            overwrite,
            &self.own_certificate_path(),
            &self.own_private_key_path(),
            DecodeScope::new(&self.allocation_budget),
        )
    }

    /// Validates the certificate according to the strictness set in the CertificateStore itself.
    /// Validation might include checking the issue time, expiration time, revocation, trust chain
    /// etc. In the first instance this function will only check if the cert is recognized
    /// and is already contained in the trusted or rejected folder. Unknown certificates are
    /// persisted according to the configured trust policy; persistence never grants trust on failure.
    ///
    /// # Errors
    ///
    /// A non `Good` status code indicates a failure in the cert or in some action required in
    /// order to validate it.
    ///
    pub fn validate_application_instance_cert(
        &self,
        cert: &X509,
        security_policy: SecurityPolicy,
        hostname: Option<&str>,
        application_uri: Option<&str>,
    ) -> Result<(), Error> {
        security_policy.ensure_supported()?;
        let cert_file_name = CertificateStore::cert_file_name(cert).map_err(|_| {
            Error::new(
                StatusCode::BadCertificateInvalid,
                "Certificate identity cannot be read",
            )
        })?;
        let rejected = self.rejected_certs_dir();
        if !rejected.is_dir() {
            if rejected.exists() {
                return Err(Error::new(
                    StatusCode::BadCertificateUntrusted,
                    "Certificate validation denied; rejected persistence failed",
                ));
            }
            return Err(Error::new(
                StatusCode::BadUnexpectedError,
                "Rejected certificate directory is unavailable",
            ));
        }
        if rejected.join(cert_file_name.as_str()).exists() {
            return Err(Error::new(
                StatusCode::BadSecurityChecksFailed,
                "Certificate is explicitly rejected",
            ));
        }
        if !self.trusted_certs_dir().is_dir() {
            if self.trust_unknown_certs {
                return Err(Error::new(
                    StatusCode::BadUnexpectedError,
                    "Cannot persist newly trusted certificate",
                ));
            }
            return Err(Error::new(
                StatusCode::BadUnexpectedError,
                "Trusted certificate directory is unavailable",
            ));
        }
        let purpose = if hostname.is_some() {
            validation::CertificatePurpose::ServerApplication
        } else {
            validation::CertificatePurpose::ClientApplication
        };
        let outcome = validation::validate(
            self,
            cert,
            security_policy,
            purpose,
            hostname,
            application_uri,
        )?;
        if !outcome.trusted && !self.trust_unknown_certs {
            if self.store_rejected_cert(cert).is_err() {
                return Err(Error::new(
                    StatusCode::BadCertificateUntrusted,
                    "Certificate is unknown and untrusted; rejected persistence failed",
                ));
            }
            return Err(Error::new(
                StatusCode::BadCertificateUntrusted,
                "Certificate is unknown and untrusted",
            ));
        }
        if self.trust_unknown_certs && !outcome.exact_peer_pin {
            self.store_trusted_cert(cert).map_err(|_| {
                Error::new(
                    StatusCode::BadUnexpectedError,
                    "Cannot persist newly trusted certificate",
                )
            })?;
        }
        Ok(())
    }

    /// Validate user-certificate cryptography before the independent authenticator
    /// applies its own user allowlist. This never grants application-channel trust.
    pub(crate) fn validate_user_identity_cert(
        &self,
        cert: &X509,
        security_policy: SecurityPolicy,
    ) -> Result<(), Error> {
        security_policy.ensure_supported()?;
        let _validated = validation::validate(
            self,
            cert,
            security_policy,
            validation::CertificatePurpose::User,
            None,
            None,
        )?;
        Ok(())
    }

    /// Returns a certificate file name from the cert's issuer and thumbprint fields.
    /// File name is either "prefix - \[thumbprint\].der" or "thumbprint.der" depending on
    /// the cert's common name being empty or not
    pub fn cert_file_name(cert: &X509) -> Result<Decoded<String>, Error> {
        struct FilenamePrefix<'a>(&'a str);
        impl std::fmt::Display for FilenamePrefix<'_> {
            fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                for part in self.0.split('/') {
                    formatter.write_str(part)?;
                }
                Ok(())
            }
        }
        let scope = DecodeScope::new(cert.allocation_budget());
        let temporary = scope.child()?;
        let prefix = match cert.common_name() {
            Ok(name) => {
                let text = temporary.format(format_args!("{name}"))?;
                Some(temporary.finish(text))
            }
            Err(_) => None,
        };
        let digest = cert.thumbprint().map_err(|_| {
            Error::new(
                StatusCode::BadCertificateInvalid,
                "Certificate digest is unavailable",
            )
        })?;
        let mut hex = [0u8; 40];
        for (target, byte) in hex.as_chunks_mut::<2>().0.iter_mut().zip(digest.value()) {
            const DIGITS: &[u8; 16] = b"0123456789abcdef";
            target[0] = DIGITS[usize::from(byte >> 4)];
            target[1] = DIGITS[usize::from(byte & 15)];
        }
        let hex = std::str::from_utf8(&hex).map_err(|_| {
            Error::new(
                StatusCode::BadInternalError,
                "Certificate digest encoding failed",
            )
        })?;
        let filename = match prefix
            .as_ref()
            .map(|value| value.trim())
            .filter(|value| !value.is_empty())
        {
            Some(prefix) => scope.format(format_args!("{} [{hex}].der", FilenamePrefix(prefix)))?,
            None => scope.format(format_args!("{hex}.der"))?,
        };
        Ok(scope.finish(filename))
    }

    /// Creates the PKI directory structure
    ///
    /// # Errors
    ///
    /// A string description of any failure
    ///
    pub fn ensure_pki_path(&self) -> Result<(), String> {
        let mut path = self.pki_path.clone();
        let subdirs = [TRUSTED_CERTS_DIR, REJECTED_CERTS_DIR];
        for subdir in &subdirs {
            path.push(subdir);
            CertificateStore::ensure_dir(&path)?;
            path.pop();
        }
        Ok(())
    }

    /// Ensure the directory exists, creating it if necessary
    ///
    /// # Errors
    ///
    /// A string description of any failure
    ///
    fn ensure_dir(path: &Path) -> Result<(), String> {
        if path.exists() {
            if !path.is_dir() {
                Err(format!("{} is not a directory ", path.display()))
            } else {
                Ok(())
            }
        } else {
            std::fs::create_dir_all(path)
                .map_err(|_| format!("Cannot make directories for {}", path.display()))
        }
    }

    /// Get path to application instance certificate
    pub fn own_certificate_path(&self) -> PathBuf {
        let mut path = PathBuf::from(&self.pki_path);
        path.push(&self.own_certificate_path);
        path
    }

    /// Get path to application instance private key
    pub fn own_private_key_path(&self) -> PathBuf {
        let mut path = PathBuf::from(&self.pki_path);
        path.push(&self.own_private_key_path);
        path
    }

    /// Get the path to the rejected certs dir
    pub fn rejected_certs_dir(&self) -> PathBuf {
        let mut path = PathBuf::from(&self.pki_path);
        path.push(REJECTED_CERTS_DIR);
        path
    }

    /// Get the path to the trusted certs dir
    pub fn trusted_certs_dir(&self) -> PathBuf {
        let mut path = PathBuf::from(&self.pki_path);
        path.push(TRUSTED_CERTS_DIR);
        path
    }

    /// Write a cert to the rejected directory. If the write succeeds, the function
    /// returns a path to the written file.
    ///
    /// # Errors
    ///
    /// A string description of any failure
    ///
    pub fn store_rejected_cert(&self, cert: &X509) -> Result<PathBuf, String> {
        // Store the cert in the rejected folder where untrusted certs go
        let cert_file_name =
            CertificateStore::cert_file_name(cert).map_err(|error| error.to_string())?;
        let mut cert_path = self.rejected_certs_dir();
        cert_path.push(cert_file_name.as_str());
        let _ = CertificateStore::store_cert(cert, &cert_path, true)?;
        Ok(cert_path)
    }

    /// Writes a cert to the trusted directory. If the write succeeds, the function
    /// returns a path to the written file.
    ///
    /// # Errors
    ///
    /// A string description of any failure
    ///
    fn store_trusted_cert(&self, cert: &X509) -> Result<PathBuf, String> {
        // Store the cert in the trusted folder where trusted certs go
        let cert_file_name =
            CertificateStore::cert_file_name(cert).map_err(|error| error.to_string())?;
        let mut cert_path = self.trusted_certs_dir();
        cert_path.push(cert_file_name.as_str());
        let _ = CertificateStore::store_cert(cert, &cert_path, true)?;
        Ok(cert_path)
    }

    /// Writes a cert to the specified directory
    ///
    /// # Errors
    ///
    /// A string description of any failure
    ///
    fn store_cert(cert: &X509, path: &Path, overwrite: bool) -> Result<usize, String> {
        let der = cert.as_der();
        info!("Writing X509 cert to {}", path.display());
        CertificateStore::write_to_file(der, path, overwrite)
    }

    /// Read one complete regular DER or PEM certificate in the original allocation domain.
    /// Symlinks and special files are rejected before opening; Unix opens also fence replacement.
    /// Typed I/O, decode and resource failures retain their original causes.
    pub fn read_cert(path: &Path, scope: DecodeScope) -> Result<X509, Error> {
        let invalid = |reason| Error::with_static(StatusCode::BadCertificateInvalid, reason);
        let pem = match path.extension().and_then(|value| value.to_str()) {
            Some("der") => false,
            Some("pem") => true,
            _ => return Err(invalid("Only .der and .pem certificates are supported")),
        };
        let metadata = fs::symlink_metadata(path)?;
        if !metadata.file_type().is_file() {
            return Err(invalid("Certificate must be a regular file"));
        }
        let mut options = OpenOptions::new();
        options.read(true);
        #[cfg(unix)]
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
        let mut file = options.open(path)?;
        let metadata = file.metadata()?;
        let maximum = if pem {
            crate::x509::MAX_CERT_ENCODED_BYTES
        } else {
            crate::x509::MAX_CERT_DER_BYTES
        };
        let length = usize::try_from(metadata.len())
            .map_err(|_| invalid("Certificate length exceeds admission"))?;
        if !metadata.is_file() || length == 0 || length > maximum {
            return Err(invalid("Certificate size or file type is invalid"));
        }
        let temporary = scope.child()?;
        let mut bytes = Zeroizing::new(temporary.vector::<u8>(length)?);
        bytes.resize(length, 0);
        file.read_exact(&mut bytes)?;
        if file.read(&mut [0u8; 1])? != 0 {
            return Err(invalid("Certificate changed during bounded read"));
        }
        let bytes = temporary.finish(bytes);
        if pem {
            X509::from_pem(&bytes, scope)
        } else {
            X509::from_der(&bytes, scope)
        }
    }

    /// Writes bytes to file and returns the size written, or an error reason for failure.
    ///
    /// # Errors
    ///
    /// A string description of any failure
    ///
    fn stage_file(bytes: &[u8], target: &Path) -> Result<NamedTempFile, String> {
        if target
            .try_exists()
            .map_err(|_| "Cannot inspect material path")?
            && !fs::symlink_metadata(target)
                .map_err(|_| "Cannot inspect material path")?
                .file_type()
                .is_file()
        {
            return Err("Material target must be a regular file".into());
        }
        let parent = target
            .parent()
            .filter(|path| !path.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        Self::ensure_dir(parent)?;
        let mut staged = NamedTempFile::new_in(parent).map_err(|_| "Cannot stage material file")?;
        #[cfg(unix)]
        staged
            .as_file()
            .set_permissions(fs::Permissions::from_mode(0o600))
            .map_err(|_| "Cannot restrict material file")?;
        staged
            .write_all(bytes)
            .map_err(|_| "Cannot write complete staged material")?;
        staged
            .as_file()
            .sync_all()
            .map_err(|_| "Cannot sync staged material")?;
        Ok(staged)
    }

    fn write_to_file(bytes: &[u8], file_path: &Path, overwrite: bool) -> Result<usize, String> {
        let staged = Self::stage_file(bytes, file_path)?;
        if overwrite {
            staged
                .persist(file_path)
                .map_err(|_| "Cannot publish material file")?;
        } else {
            staged
                .persist_noclobber(file_path)
                .map_err(|_| "Material file exists or cannot be published")?;
        }
        Ok(bytes.len())
    }
}

#[cfg(test)]
mod material_tests {
    use super::*;
    use crate::tests::fixture_scope;
    use std::error::Error;
    #[cfg(unix)]
    use std::os::unix::fs::symlink;

    fn profile() -> X509Data {
        X509Data {
            key_size: 2048,
            common_name: "Material lifecycle fixture".into(),
            organization: "ng-gateway".into(),
            organizational_unit: "tests".into(),
            country: "IE".into(),
            state: "Dublin".into(),
            alt_host_names: vec!["localhost".into()].into(),
            certificate_duration_days: 1,
        }
    }

    #[test]
    fn generated_identity_roundtrips_private_material_and_rejects_mismatched_pair(
    ) -> Result<(), Box<dyn Error>> {
        let directory = tempfile::tempdir()?;
        let cert_path = directory.path().join("certificate.der");
        let key_path = directory.path().join("private.pem");
        let (cert, _) = CertificateStore::create_certificate_and_key(
            &profile(),
            false,
            &cert_path,
            &key_path,
            fixture_scope(),
        )?;
        let loaded = CertificateStore::read_private_key(&key_path, fixture_scope())?;
        assert!(cert.matches_private_key(&loaded));
        #[cfg(unix)]
        assert_eq!(fs::metadata(&key_path)?.permissions().mode() & 0o777, 0o600);
        let other_cert = directory.path().join("other.der");
        let other_key = directory.path().join("other.pem");
        CertificateStore::create_certificate_and_key(
            &profile(),
            false,
            &other_cert,
            &other_key,
            fixture_scope(),
        )?;
        let before_cert = fs::read(&cert_path)?;
        let before_key = Zeroizing::new(fs::read(&other_key)?);
        let (_, selected_cert, selected_key) = CertificateStore::new_with_x509_data(
            directory.path(),
            true,
            Some(&cert_path),
            Some(&other_key),
            Some(profile()),
            {
                let root = ByteBudget::control_bytes().expect("test root layout");
                ByteBudget::try_new(root.checked_add(1024 * 1024).expect("test quota total"))
                    .expect("test budget admission")
            },
        );
        assert!(selected_cert.is_none() && selected_key.is_none());
        assert_eq!(fs::read(&cert_path)?, before_cert);
        assert_eq!(fs::read(&other_key)?.as_slice(), before_key.as_slice());
        Ok(())
    }

    #[test]
    fn failed_identity_staging_and_existing_key_preserve_files() -> Result<(), Box<dyn Error>> {
        let directory = tempfile::tempdir()?;
        let certificate = directory.path().join("certificate.der");
        let key = directory.path().join("private.pem");
        CertificateStore::create_certificate_and_key(
            &profile(),
            false,
            &certificate,
            &key,
            fixture_scope(),
        )?;
        let previous_certificate = fs::read(&certificate)?;
        let previous_key = Zeroizing::new(fs::read(&key)?);
        let blocked = directory.path().join("blocked");
        fs::write(&blocked, b"existing user material")?;
        assert!(CertificateStore::create_certificate_and_key(
            &profile(),
            true,
            &certificate,
            &blocked.join("private.pem"),
            fixture_scope(),
        )
        .is_err());
        assert_eq!(fs::read(&certificate)?, previous_certificate);
        assert_eq!(fs::read(&key)?.as_slice(), previous_key.as_slice());
        let absent_certificate = directory.path().join("absent.der");
        assert!(CertificateStore::create_certificate_and_key(
            &profile(),
            false,
            &absent_certificate,
            &key,
            fixture_scope(),
        )
        .is_err());
        assert!(!absent_certificate.exists());
        assert_eq!(fs::read(&key)?.as_slice(), previous_key.as_slice());
        assert_eq!(fs::read(&blocked)?, b"existing user material");
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn private_key_read_rejects_shared_permissions_symlink_and_nonregular_file(
    ) -> Result<(), Box<dyn Error>> {
        let directory = tempfile::tempdir()?;
        let certificate = directory.path().join("certificate.der");
        let key = directory.path().join("private.pem");
        CertificateStore::create_certificate_and_key(
            &profile(),
            false,
            &certificate,
            &key,
            fixture_scope(),
        )?;
        fs::set_permissions(&key, fs::Permissions::from_mode(0o644))?;
        assert!(CertificateStore::read_private_key(&key, fixture_scope()).is_err());
        fs::set_permissions(&key, fs::Permissions::from_mode(0o600))?;
        assert!(CertificateStore::read_private_key(&key, fixture_scope()).is_ok());
        let link = directory.path().join("key-link.pem");
        symlink(&key, &link)?;
        assert!(CertificateStore::read_private_key(&link, fixture_scope()).is_err());
        assert!(CertificateStore::read_private_key(directory.path(), fixture_scope()).is_err());
        let occupied = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(0).expect("test quota total"))
                .expect("test budget admission")
        };
        let refused = CertificateStore::read_private_key(&key, DecodeScope::new(&occupied));
        assert!(
            matches!(refused, Err(ref error) if error.status() == StatusCode::BadEncodingLimitsExceeded)
        );
        assert_eq!(
            occupied.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }

    #[test]
    fn private_key_admission_refusal_recovers_in_the_same_domain() -> Result<(), Box<dyn Error>> {
        let directory = tempfile::tempdir()?;
        let certificate = directory.path().join("certificate.der");
        let key = directory.path().join("private.pem");
        let (cert, _) = CertificateStore::create_certificate_and_key(
            &profile(),
            false,
            &certificate,
            &key,
            fixture_scope(),
        )?;
        let root = ByteBudget::control_bytes()?;
        let budget = ByteBudget::try_new(root + 1024 * 1024)?;
        let baseline = budget.used_bytes();
        let held = budget
            .reserve(budget.limit() - baseline)
            .ok_or("cannot occupy the test domain")?;
        let refused = CertificateStore::read_private_key(&key, DecodeScope::new(&budget));
        assert!(
            matches!(refused, Err(ref error) if error.status() == StatusCode::BadEncodingLimitsExceeded)
        );
        drop(held);
        assert_eq!(budget.used_bytes(), baseline);
        let loaded = CertificateStore::read_private_key(&key, DecodeScope::new(&budget))?;
        assert!(cert.matches_private_key(&loaded));
        assert!(budget.used_bytes() > baseline);
        drop(loaded);
        assert_eq!(budget.used_bytes(), baseline);
        Ok(())
    }
}
