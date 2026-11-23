//! Bounded trust material and vetted certificate-path verification for one original store.

use super::{CertificateStore, X509};
use aws_lc_rs::signature;
use der::{
    asn1::{AnyRef, BitStringRef, ObjectIdentifier, OctetStringRef},
    Decode, Encode, Reader, Sequence, SliceReader, Tag, TagNumber, Tagged,
};
use ng_gateway_pki::pem::{Document, Limits, Role};
use opcua_types::{admission::DecodeScope, EncodingResult, Error, StatusCode};
use rustls_pki_types::{
    AlgorithmIdentifier, CertificateDer, InvalidSignature, SignatureVerificationAlgorithm, UnixTime,
};
use sha1::{Digest, Sha1};
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
use std::{
    fs::{self, File, OpenOptions},
    io::Read,
    path::Path,
    sync::{Mutex, TryLockError},
};
use webpki::{
    anchor_from_trusted_cert, BorrowedCertRevocationList, CertRevocationList, EndEntityCert,
    ExpirationPolicy, KeyUsage, RevocationOptionsBuilder,
};

/// Matches the existing product certificate-pin contract for each material role.
const MAX_MATERIALS: usize = 64;
/// Existing product DER and encoded material ceilings apply before file reads.
const MAX_DER_BYTES: usize = 64 * 1024;
const MAX_ENCODED_BYTES: usize = 128 * 1024;
/// Synchronous verification never creates a waiting CPU queue on an I/O worker.
static VALIDATION_CPU: Mutex<()> = Mutex::new(());

/// One original-domain decoded public input; borrowed parser views never outlive it.
struct Material {
    bytes: Vec<u8>,
    trusted: bool,
}

/// Preserve the existing thumbprint filename identity without parsing another owned tree.
fn filename_matches(path: &Path, der: &[u8]) -> bool {
    let Some(filename) = path.file_name().and_then(|name| name.to_str()) else {
        return false;
    };
    let stem = filename
        .strip_suffix(".der")
        .or_else(|| filename.strip_suffix(".pem"));
    let Some(stem) = stem else {
        return false;
    };
    let thumbprint = stem
        .rsplit_once('[')
        .and_then(|(_, hash)| hash.strip_suffix(']'))
        .unwrap_or(stem);
    let digest = Sha1::digest(der);
    let digits = b"0123456789abcdef";
    thumbprint.len() == 40
        && thumbprint
            .as_bytes()
            .as_chunks::<2>()
            .0
            .iter()
            .zip(digest.iter())
            .all(|(hex, byte)| {
                hex[0].to_ascii_lowercase() == digits[usize::from(byte >> 4)]
                    && hex[1].to_ascii_lowercase() == digits[usize::from(byte & 15)]
            })
}

/// Trust is returned only after the complete path and certificate checks succeeded.
pub(super) struct ValidatedTrust {
    pub(super) trusted: bool,
    pub(super) exact_peer_pin: bool,
}

/// Certificate purpose is supplied by the actual authentication boundary.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum CertificatePurpose {
    /// A remote server application additionally carries hostname and application URI checks.
    ServerApplication,
    /// A remote client application proves an application identity, not a user identity.
    ClientApplication,
    /// A user identity proves possession before the separate authenticator authorizes it.
    User,
}

#[derive(Sequence)]
struct SignedCertificate<'a> {
    tbs: AnyRef<'a>,
    algorithm: AnyRef<'a>,
    signature: BitStringRef<'a>,
}

/// Borrow an extension payload without allocating an owned extension/SAN/EKU tree.
fn extension(bytes: &[u8], wanted: ObjectIdentifier) -> EncodingResult<Option<&[u8]>> {
    let cert = SignedCertificate::from_der(bytes).map_err(|_| invalid())?;
    let mut reader = SliceReader::new(cert.tbs.value()).map_err(|_| invalid())?;
    let first = AnyRef::decode(&mut reader).map_err(|_| invalid())?;
    if first.tag() != Tag::Integer {
        let _serial = AnyRef::decode(&mut reader).map_err(|_| invalid())?;
    }
    let _signature_algorithm = AnyRef::decode(&mut reader).map_err(|_| invalid())?;
    let _issuer = AnyRef::decode(&mut reader).map_err(|_| invalid())?;
    let _validity = AnyRef::decode(&mut reader).map_err(|_| invalid())?;
    let _subject = AnyRef::decode(&mut reader).map_err(|_| invalid())?;
    let _public_key = AnyRef::decode(&mut reader).map_err(|_| invalid())?;
    let mut found = None;
    while !reader.is_finished() {
        let field = AnyRef::decode(&mut reader).map_err(|_| invalid())?;
        if !field.tag().is_context_specific() || field.tag().number() != TagNumber::N3 {
            continue;
        }
        let sequence = AnyRef::from_der(field.value()).map_err(|_| invalid())?;
        let mut extensions = SliceReader::new(sequence.value()).map_err(|_| invalid())?;
        while !extensions.is_finished() {
            let item = AnyRef::decode(&mut extensions).map_err(|_| invalid())?;
            let mut value = SliceReader::new(item.value()).map_err(|_| invalid())?;
            let oid = ObjectIdentifier::decode(&mut value).map_err(|_| invalid())?;
            if value.peek_tag().map_err(|_| invalid())? == Tag::Boolean {
                let _critical = bool::decode(&mut value).map_err(|_| invalid())?;
            }
            let data = OctetStringRef::decode(&mut value).map_err(|_| invalid())?;
            if oid == wanted {
                if found.is_some() {
                    return Err(invalid());
                }
                found = Some(data.as_bytes());
            }
        }
    }
    Ok(found)
}

fn certificate_usage(bytes: &[u8], purpose: CertificatePurpose) -> EncodingResult<()> {
    let bad_usage = || {
        Error::new(
            StatusCode::BadCertificateUseNotAllowed,
            "Certificate usage does not match its authentication purpose",
        )
    };
    let constraints =
        extension(bytes, const_oid::db::rfc5280::ID_CE_BASIC_CONSTRAINTS)?.ok_or_else(bad_usage)?;
    let constraints =
        x509_cert::ext::pkix::BasicConstraints::from_der(constraints).map_err(|_| invalid())?;
    if constraints.ca || constraints.path_len_constraint.is_some() {
        return Err(bad_usage());
    }
    let usage = extension(bytes, const_oid::db::rfc5280::ID_CE_KEY_USAGE)?
        .map(x509_cert::ext::pkix::KeyUsage::from_der)
        .transpose()
        .map_err(|_| invalid())?;
    if usage.is_some_and(|value| value.key_cert_sign()) {
        return Err(bad_usage());
    }
    if purpose == CertificatePurpose::User {
        // Part 6 user certificates do not inherit application SAN, encryption KU
        // or mandatory application EKU. Any declared KU must permit the actual proof.
        if usage.is_some_and(|value| !value.digital_signature())
            || extension(
                bytes,
                const_oid::db::rfc5280::ID_CE_AUTHORITY_KEY_IDENTIFIER,
            )?
            .is_none()
        {
            return Err(bad_usage());
        }
        return Ok(());
    }
    let usage = usage.ok_or_else(bad_usage)?;
    if !usage.digital_signature()
        || !usage.non_repudiation()
        || !usage.key_encipherment()
        || !usage.data_encipherment()
    {
        return Err(bad_usage());
    }
    let eku =
        extension(bytes, const_oid::db::rfc5280::ID_CE_EXT_KEY_USAGE)?.ok_or_else(bad_usage)?;
    let sequence = AnyRef::from_der(eku).map_err(|_| invalid())?;
    let mut purposes = SliceReader::new(sequence.value()).map_err(|_| invalid())?;
    let wanted = if purpose == CertificatePurpose::ServerApplication {
        const_oid::db::rfc5280::ID_KP_SERVER_AUTH
    } else {
        const_oid::db::rfc5280::ID_KP_CLIENT_AUTH
    };
    let mut found = false;
    while !purposes.is_finished() {
        found |= ObjectIdentifier::decode(&mut purposes).map_err(|_| invalid())? == wanted;
    }
    if found {
        Ok(())
    } else {
        Err(bad_usage())
    }
}

/// Check the required user subject attribute through borrowed DER views.
fn has_common_name(bytes: &[u8]) -> EncodingResult<bool> {
    let cert = SignedCertificate::from_der(bytes).map_err(|_| invalid())?;
    let mut reader = SliceReader::new(cert.tbs.value()).map_err(|_| invalid())?;
    let first = AnyRef::decode(&mut reader).map_err(|_| invalid())?;
    if first.tag() != Tag::Integer {
        let _serial = AnyRef::decode(&mut reader).map_err(|_| invalid())?;
    }
    let _signature = AnyRef::decode(&mut reader).map_err(|_| invalid())?;
    let _issuer = AnyRef::decode(&mut reader).map_err(|_| invalid())?;
    let _validity = AnyRef::decode(&mut reader).map_err(|_| invalid())?;
    let subject = AnyRef::decode(&mut reader).map_err(|_| invalid())?;
    let mut names = SliceReader::new(subject.value()).map_err(|_| invalid())?;
    while !names.is_finished() {
        let set = AnyRef::decode(&mut names).map_err(|_| invalid())?;
        let mut attributes = SliceReader::new(set.value()).map_err(|_| invalid())?;
        while !attributes.is_finished() {
            let attribute = AnyRef::decode(&mut attributes).map_err(|_| invalid())?;
            let mut fields = SliceReader::new(attribute.value()).map_err(|_| invalid())?;
            let oid = ObjectIdentifier::decode(&mut fields).map_err(|_| invalid())?;
            let value = AnyRef::decode(&mut fields).map_err(|_| invalid())?;
            if oid == const_oid::db::rfc4519::COMMON_NAME && !value.value().is_empty() {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

/// The vetted CRL parser checks nextUpdate; also require thisUpdate to have begun.
fn current_crl(bytes: &[u8]) -> EncodingResult<()> {
    let signed = SignedCertificate::from_der(bytes).map_err(|_| invalid())?;
    let mut reader = SliceReader::new(signed.tbs.value()).map_err(|_| invalid())?;
    let _version = u8::decode(&mut reader).map_err(|_| invalid())?;
    let _algorithm = AnyRef::decode(&mut reader).map_err(|_| invalid())?;
    let _issuer = AnyRef::decode(&mut reader).map_err(|_| invalid())?;
    let issued = x509_cert::time::Time::decode(&mut reader)
        .map_err(|_| invalid())?
        .to_unix_duration()
        .as_secs();
    let expires = x509_cert::time::Time::decode(&mut reader)
        .map_err(|_| invalid())?
        .to_unix_duration()
        .as_secs();
    let now = UnixTime::now().as_secs();
    if issued > expires || now < issued || now > expires {
        return Err(Error::new(
            StatusCode::BadCertificateRevocationUnknown,
            "Certificate revocation list is not current",
        ));
    }
    Ok(())
}

/// Scalar trust-anchor properties decoded without an owned certificate tree.
fn root_policy(bytes: &[u8], peer_is_root: bool) -> EncodingResult<()> {
    let cert = SignedCertificate::from_der(bytes).map_err(|_| invalid())?;
    let mut reader = SliceReader::new(cert.tbs.value()).map_err(|_| invalid())?;
    let first = AnyRef::decode(&mut reader).map_err(|_| invalid())?;
    if first.tag() != Tag::Integer {
        let _serial = AnyRef::decode(&mut reader).map_err(|_| invalid())?;
    }
    let _algorithm = AnyRef::decode(&mut reader).map_err(|_| invalid())?;
    let _issuer = AnyRef::decode(&mut reader).map_err(|_| invalid())?;
    let validity = AnyRef::decode(&mut reader)
        .map_err(|_| invalid())?
        .decode_as::<x509_cert::time::Validity>()
        .map_err(|_| invalid())?;
    let now = UnixTime::now().as_secs();
    if now < validity.not_before.to_unix_duration().as_secs()
        || now > validity.not_after.to_unix_duration().as_secs()
    {
        return Err(Error::new(
            StatusCode::BadCertificateTimeInvalid,
            "Trust anchor validity has expired or not started",
        ));
    }
    if peer_is_root {
        return Ok(());
    }
    let _subject = AnyRef::decode(&mut reader).map_err(|_| invalid())?;
    let _public_key = AnyRef::decode(&mut reader).map_err(|_| invalid())?;
    let mut constraints = None;
    let mut key_usage = None;
    while !reader.is_finished() {
        let field = AnyRef::decode(&mut reader).map_err(|_| invalid())?;
        if !field.tag().is_context_specific() || field.tag().number() != TagNumber::N3 {
            continue;
        }
        let sequence = AnyRef::from_der(field.value()).map_err(|_| invalid())?;
        let mut extensions = SliceReader::new(sequence.value()).map_err(|_| invalid())?;
        while !extensions.is_finished() {
            let extension = AnyRef::decode(&mut extensions).map_err(|_| invalid())?;
            let mut value = SliceReader::new(extension.value()).map_err(|_| invalid())?;
            let oid = ObjectIdentifier::decode(&mut value).map_err(|_| invalid())?;
            if value.peek_tag().map_err(|_| invalid())? == Tag::Boolean {
                let _critical = bool::decode(&mut value).map_err(|_| invalid())?;
            }
            let data = OctetStringRef::decode(&mut value).map_err(|_| invalid())?;
            if oid == const_oid::db::rfc5280::ID_CE_BASIC_CONSTRAINTS {
                constraints = Some(
                    x509_cert::ext::pkix::BasicConstraints::from_der(data.as_bytes())
                        .map_err(|_| invalid())?,
                );
            } else if oid == const_oid::db::rfc5280::ID_CE_KEY_USAGE {
                key_usage = Some(
                    x509_cert::ext::pkix::KeyUsage::from_der(data.as_bytes())
                        .map_err(|_| invalid())?,
                );
            }
        }
    }
    if constraints.is_none_or(|value| !value.ca)
        || key_usage.is_none_or(|value| !value.key_cert_sign() || !value.crl_sign())
    {
        return Err(Error::new(
            StatusCode::BadCertificateUseNotAllowed,
            "Trust anchor is not an authorized certificate and CRL issuer",
        ));
    }
    Ok(())
}

fn invalid() -> Error {
    Error::new(
        StatusCode::BadCertificateInvalid,
        "Certificate material or signature is invalid",
    )
}

fn path_error(error: webpki::Error) -> Error {
    let status = match error {
        webpki::Error::CertExpired { .. } | webpki::Error::CertNotValidYet { .. } => {
            StatusCode::BadCertificateTimeInvalid
        }
        webpki::Error::CertRevoked => StatusCode::BadCertificateRevoked,
        webpki::Error::UnknownRevocationStatus | webpki::Error::CrlExpired { .. } => {
            StatusCode::BadCertificateRevocationUnknown
        }
        webpki::Error::UnknownIssuer => StatusCode::BadCertificateChainIncomplete,
        webpki::Error::RequiredEkuNotFoundContext(_) => StatusCode::BadCertificateUseNotAllowed,
        _ => StatusCode::BadCertificateInvalid,
    };
    Error::new(status, "Certificate path validation failed")
}

/// Borrow issuer and subject directly through the vetted DER reader.
fn self_issued(bytes: &[u8]) -> EncodingResult<bool> {
    let cert = SignedCertificate::from_der(bytes).map_err(|_| invalid())?;
    if cert.tbs.tag() != Tag::Sequence || cert.algorithm.tag() != Tag::Sequence {
        return Err(invalid());
    }
    let mut reader = SliceReader::new(cert.tbs.value()).map_err(|_| invalid())?;
    let first = AnyRef::decode(&mut reader).map_err(|_| invalid())?;
    if first.tag() != Tag::Integer {
        let _serial = AnyRef::decode(&mut reader).map_err(|_| invalid())?;
    }
    let _algorithm = AnyRef::decode(&mut reader).map_err(|_| invalid())?;
    let issuer = AnyRef::decode(&mut reader).map_err(|_| invalid())?;
    let _validity = AnyRef::decode(&mut reader).map_err(|_| invalid())?;
    let subject = AnyRef::decode(&mut reader).map_err(|_| invalid())?;
    Ok(issuer == subject)
}

/// Explicit low-level legacy profiles retain their existing RSA key range.
/// Shipping adapters separately reject deprecated policy selection.
#[derive(Debug)]
struct LegacySha256;

impl SignatureVerificationAlgorithm for LegacySha256 {
    fn verify_signature(
        &self,
        public_key: &[u8],
        message: &[u8],
        signature: &[u8],
    ) -> Result<(), InvalidSignature> {
        signature::UnparsedPublicKey::new(
            &signature::RSA_PKCS1_1024_8192_SHA256_FOR_LEGACY_USE_ONLY,
            public_key,
        )
        .verify(message, signature)
        .map_err(|_| InvalidSignature)
    }
    fn public_key_alg_id(&self) -> AlgorithmIdentifier {
        webpki::aws_lc_rs::RSA_PKCS1_2048_8192_SHA256.public_key_alg_id()
    }
    fn signature_alg_id(&self) -> AlgorithmIdentifier {
        webpki::aws_lc_rs::RSA_PKCS1_2048_8192_SHA256.signature_alg_id()
    }
}

/// Even a configured trust anchor must possess a valid self-signature.
fn verify_root(
    bytes: &[u8],
    algorithms: &[&dyn SignatureVerificationAlgorithm],
) -> EncodingResult<()> {
    let outer = AnyRef::from_der(bytes).map_err(|_| invalid())?;
    let cert = SignedCertificate::from_der(bytes).map_err(|_| invalid())?;
    let tbs_len: u32 = cert.tbs.encoded_len().map_err(|_| invalid())?.into();
    let signed = outer.value().get(..tbs_len as usize).ok_or_else(invalid)?;
    let signature = cert.signature.as_bytes().ok_or_else(invalid)?;
    let der = CertificateDer::from(bytes);
    let entity = EndEntityCert::try_from(&der).map_err(path_error)?;
    if algorithms.iter().any(|algorithm| {
        algorithm.signature_alg_id().as_ref() == cert.algorithm.value()
            && entity
                .verify_signature(*algorithm, signed, signature)
                .is_ok()
    }) {
        Ok(())
    } else {
        Err(invalid())
    }
}

/// Read exactly one bounded regular file; races cannot introduce extra unadmitted bytes.
fn read_material(path: &Path, role: Role, scope: &DecodeScope) -> EncodingResult<Vec<u8>> {
    let metadata = fs::symlink_metadata(path).map_err(|_| invalid())?;
    if !metadata.file_type().is_file()
        || metadata.len() == 0
        || metadata.len() > MAX_ENCODED_BYTES as u64
    {
        return Err(invalid());
    }
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    let mut file: File = options.open(path).map_err(|_| invalid())?;
    if !file
        .metadata()
        .map_err(|_| invalid())?
        .file_type()
        .is_file()
    {
        return Err(invalid());
    }
    let length = metadata.len() as usize;
    let mut bytes = scope.vector::<u8>(length)?;
    bytes.resize(length, 0);
    file.read_exact(&mut bytes).map_err(|_| invalid())?;
    let mut extra = [0u8; 1];
    if file.read(&mut extra).map_err(|_| invalid())? != 0 {
        return Err(invalid());
    }
    if bytes.starts_with(b"-----BEGIN ") {
        let document = Document::parse(
            &bytes,
            role,
            Limits {
                encoded_bytes: MAX_ENCODED_BYTES,
                decoded_block_bytes: MAX_DER_BYTES,
                decoded_total_bytes: MAX_DER_BYTES,
                blocks: 1,
            },
        )
        .map_err(|_| invalid())?;
        let block = document
            .blocks()
            .next()
            .ok_or_else(invalid)?
            .map_err(|_| invalid())?;
        let mut der = scope.vector::<u8>(block.decoded_len())?;
        der.resize(block.decoded_len(), 0);
        block.decode_into(&mut der).map_err(|_| invalid())?;
        Ok(der)
    } else if bytes.len() <= MAX_DER_BYTES {
        Ok(bytes)
    } else {
        Err(invalid())
    }
}

fn read_directory(
    path: &Path,
    trusted: bool,
    role: Role,
    scope: &DecodeScope,
    output: &mut Vec<Material>,
) -> EncodingResult<()> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(_) => return Err(invalid()),
    };
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err(invalid());
    }
    // A path is bounded before requesting each OS directory entry or cloning its name.
    scope.reserve_array::<u8>(
        path.as_os_str()
            .len()
            .checked_add(256)
            .ok_or_else(invalid)?,
    )?;
    let entries = fs::read_dir(path).map_err(|_| invalid())?;
    for (index, entry) in entries.enumerate() {
        if index >= MAX_MATERIALS {
            return Err(Error::new(
                StatusCode::BadEncodingLimitsExceeded,
                "Certificate material count exceeds its original bound",
            ));
        }
        scope.reserve_array::<u8>(
            path.as_os_str()
                .len()
                .checked_add(256)
                .ok_or_else(invalid)?,
        )?;
        let entry = entry.map_err(|_| invalid())?;
        let bytes = read_material(&entry.path(), role, scope)?;
        if trusted && !filename_matches(&entry.path(), &bytes) {
            return Err(Error::new(
                StatusCode::BadUnexpectedError,
                "Trusted certificate filename does not match its material",
            ));
        }
        output.push(Material { bytes, trusted });
    }
    Ok(())
}

/// Complete signature, path, usage, revocation and trust checks before publication.
pub(super) fn validate(
    store: &CertificateStore,
    certificate: &X509,
    policy: crate::SecurityPolicy,
    purpose: CertificatePurpose,
    hostname: Option<&str>,
    application_uri: Option<&str>,
) -> EncodingResult<ValidatedTrust> {
    let bits = certificate.key_length().map_err(|_| {
        Error::new(
            StatusCode::BadSecurityChecksFailed,
            "Certificate public key cannot be read",
        )
    })?;
    if !policy.is_valid_keylength(bits) {
        return Err(Error::new(
            StatusCode::BadSecurityChecksFailed,
            "Certificate public key length violates security policy",
        ));
    }
    if store.skip_verify_certs || !store.check_time {
        return Err(Error::new(
            StatusCode::BadNotSupported,
            "Certificate path validation requires validity and certificate checks",
        ));
    }
    let _cpu = match VALIDATION_CPU.try_lock() {
        Ok(guard) => guard,
        Err(TryLockError::WouldBlock) => {
            return Err(Error::new(
                StatusCode::BadResourceUnavailable,
                "Certificate verification CPU is busy",
            ))
        }
        Err(TryLockError::Poisoned(_)) => {
            return Err(Error::new(
                StatusCode::BadInternalError,
                "Certificate verification CPU is unavailable",
            ))
        }
    };
    let scope = DecodeScope::new(&store.allocation_budget);
    let peer = certificate.as_der();
    certificate_usage(peer, purpose)?;
    if purpose == CertificatePurpose::User && !has_common_name(peer)? {
        return Err(Error::new(
            StatusCode::BadCertificateUseNotAllowed,
            "User certificate requires a common name",
        ));
    }
    let mut certificates = scope.vector::<Material>(2 * MAX_MATERIALS + 1)?;
    read_directory(
        &store.trusted_certs_dir(),
        true,
        Role::Certificates,
        &scope,
        &mut certificates,
    )?;
    read_directory(
        &store.pki_path.join("issuers"),
        false,
        Role::Certificates,
        &scope,
        &mut certificates,
    )?;
    let exact_peer_pin = certificates
        .iter()
        .any(|item| item.trusted && item.bytes.as_slice() == peer);
    let self_signed_peer = self_issued(peer)?;
    if self_signed_peer
        && !certificates
            .iter()
            .any(|item| item.bytes.as_slice() == peer)
    {
        let mut copy = scope.vector::<u8>(peer.len())?;
        copy.extend_from_slice(peer);
        certificates.push(Material {
            bytes: copy,
            trusted: false,
        });
    }
    let mut lists = scope.vector::<Material>(MAX_MATERIALS)?;
    read_directory(
        &store.pki_path.join("crl"),
        false,
        Role::RevocationLists,
        &scope,
        &mut lists,
    )?;
    let mut crls = scope.vector::<CertRevocationList<'_>>(lists.len())?;
    for item in &lists {
        current_crl(&item.bytes)?;
        crls.push(
            BorrowedCertRevocationList::from_der(&item.bytes)
                .map_err(path_error)?
                .into(),
        );
    }
    let mut crl_refs = scope.vector::<&CertRevocationList<'_>>(crls.len())?;
    crl_refs.extend(crls.iter());
    let mut algorithms = scope
        .vector::<&dyn SignatureVerificationAlgorithm>(webpki::ALL_VERIFICATION_ALGS.len() + 1)?;
    let legacy = LegacySha256;
    if matches!(
        policy,
        crate::SecurityPolicy::Basic128Rsa15 | crate::SecurityPolicy::Basic256
    ) {
        algorithms.push(&legacy);
    }
    // A matching algorithm's verification failure is terminal in webpki. The
    // explicitly selected legacy key range must precede the modern RSA range.
    algorithms.extend_from_slice(webpki::ALL_VERIFICATION_ALGS);
    let mut intermediate = scope.vector::<CertificateDer<'_>>(certificates.len())?;
    for item in &certificates {
        if item.bytes.as_slice() != peer && !self_issued(&item.bytes)? {
            intermediate.push(CertificateDer::from(item.bytes.as_slice()));
        }
    }
    let peer_der = CertificateDer::from(peer);
    let entity = EndEntityCert::try_from(&peer_der).map_err(path_error)?;
    let usage =
        KeyUsage::required_if_present(if purpose == CertificatePurpose::ServerApplication {
            const_oid::db::rfc5280::ID_KP_SERVER_AUTH.as_bytes()
        } else {
            const_oid::db::rfc5280::ID_KP_CLIENT_AUTH.as_bytes()
        });
    let mut last_error = Error::new(
        StatusCode::BadCertificateChainIncomplete,
        "Certificate issuer chain is incomplete",
    );
    for root in &certificates {
        if !self_issued(&root.bytes)? {
            continue;
        }
        if root.bytes.as_slice() != peer {
            let constraints =
                extension(&root.bytes, const_oid::db::rfc5280::ID_CE_BASIC_CONSTRAINTS)?;
            let authority = constraints
                .map(x509_cert::ext::pkix::BasicConstraints::from_der)
                .transpose()
                .map_err(|_| invalid())?
                .is_some_and(|value| value.ca);
            if !authority {
                continue;
            }
        }
        verify_root(&root.bytes, &algorithms)?;
        root_policy(&root.bytes, root.bytes.as_slice() == peer)?;
        let root_der = CertificateDer::from(root.bytes.as_slice());
        let anchors = [anchor_from_trusted_cert(&root_der).map_err(path_error)?];
        let revocation = if self_signed_peer && root.bytes.as_slice() == peer {
            None
        } else {
            if crl_refs.is_empty() {
                last_error = Error::new(
                    StatusCode::BadCertificateRevocationUnknown,
                    "CA-issued certificate requires a current signed revocation list",
                );
                continue;
            }
            Some(
                RevocationOptionsBuilder::new(&crl_refs)
                    .map_err(|_| invalid())?
                    .with_expiration_policy(ExpirationPolicy::Enforce)
                    .build(),
            )
        };
        match entity.verify_for_usage(
            &algorithms,
            &anchors,
            &intermediate,
            UnixTime::now(),
            usage,
            revocation,
            None,
        ) {
            Ok(path) => {
                if let Some(hostname) = hostname {
                    certificate.validate_hostname(hostname)?;
                }
                if let Some(uri) = application_uri {
                    certificate.validate_application_uri(uri)?;
                }
                let trusted = exact_peer_pin
                    || root.trusted
                    || path.intermediate_certificates().any(|cert| {
                        certificates.iter().any(|material| {
                            material.trusted && material.bytes.as_slice() == cert.der().as_ref()
                        })
                    });
                return Ok(ValidatedTrust {
                    trusted,
                    exact_peer_pin,
                });
            }
            Err(error) => last_error = path_error(error),
        }
    }
    Err(last_error)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ng_gateway_runtime::admission::ByteBudget;
    use x509_cert::ext::AsExtension;

    /// A user proof does not inherit application encryption KU or mandatory application EKU.
    #[test]
    fn user_usage_accepts_signing_only_and_still_refuses_missing_issuer_identity(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let (cert, _) = crate::tests::make_test_cert_2048();
        let mut decoded = x509_cert::Certificate::from_der(cert.as_der())?;
        let extensions = decoded
            .tbs_certificate
            .extensions
            .as_mut()
            .ok_or("fixture has no extensions")?;
        extensions.retain(|item| {
            ![
                const_oid::db::rfc5280::ID_CE_KEY_USAGE,
                const_oid::db::rfc5280::ID_CE_EXT_KEY_USAGE,
                const_oid::db::rfc5280::ID_CE_SUBJECT_ALT_NAME,
            ]
            .contains(&item.extn_id)
        });
        extensions.push(
            x509_cert::ext::pkix::KeyUsage(
                x509_cert::ext::pkix::KeyUsages::DigitalSignature.into(),
            )
            .to_extension(&decoded.tbs_certificate.subject, extensions)?,
        );
        // This test checks purpose fields only; the independent CA-backed token
        // regression separately verifies the certificate signature and full proof.
        let der = decoded.to_der()?;
        assert!(has_common_name(&der)?);
        certificate_usage(&der, CertificatePurpose::User)?;
        for purpose in [
            CertificatePurpose::ClientApplication,
            CertificatePurpose::ServerApplication,
        ] {
            assert_eq!(
                certificate_usage(&der, purpose)
                    .expect_err("application certificates require their own profile")
                    .status(),
                StatusCode::BadCertificateUseNotAllowed
            );
        }
        decoded
            .tbs_certificate
            .extensions
            .as_mut()
            .ok_or("fixture has no extensions")?
            .retain(|item| item.extn_id != const_oid::db::rfc5280::ID_CE_AUTHORITY_KEY_IDENTIFIER);
        assert_eq!(
            certificate_usage(&decoded.to_der()?, CertificatePurpose::User)
                .expect_err("user certificate requires its issuer key identity")
                .status(),
            StatusCode::BadCertificateUseNotAllowed
        );
        Ok(())
    }

    /// A configured pin cannot turn a corrupted certificate signature into trust.
    #[test]
    fn exact_pin_never_bypasses_certificate_self_signature(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let _fixture_cpu = crate::tests::CERTIFICATE_VALIDATION_TEST_CPU
            .lock()
            .expect("certificate validation fixture scheduling lock");
        let (cert, _) = crate::tests::make_test_cert_2048();
        let root = tempfile::tempdir()?;
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(
                root.checked_add(opcua_types::ContextOwned::DEFAULT_ALLOCATION_BYTES)
                    .expect("test quota total"),
            )
            .expect("test budget admission")
        };
        let store = CertificateStore::new(root.path(), budget.clone());
        store.ensure_pki_path()?;
        store.store_trusted_cert(&cert)?;
        store.validate_application_instance_cert(
            &cert,
            crate::SecurityPolicy::Basic256Sha256,
            None,
            None,
        )?;
        let mut bytes = cert.as_der().to_vec();
        let last = bytes
            .last_mut()
            .ok_or("certificate has no signature octet")?;
        *last ^= 1;
        let invalid_cert = X509::from_der(&bytes, DecodeScope::new(&budget))?;
        store.store_trusted_cert(&invalid_cert)?;
        let before = budget.used_bytes();
        let error = store
            .validate_application_instance_cert(
                &invalid_cert,
                crate::SecurityPolicy::Basic256Sha256,
                None,
                None,
            )
            .expect_err("invalid pinned signature must be refused");
        assert_eq!(error.status(), StatusCode::BadCertificateInvalid);
        assert_eq!(
            budget.used_bytes(),
            before,
            "all temporary validation inputs retire on refusal"
        );
        Ok(())
    }

    /// Original-domain refusal precedes material read/decode, and credit returns after success.
    #[test]
    fn validation_uses_original_budget_and_recovers_without_trust_mutation(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let _fixture_cpu = crate::tests::CERTIFICATE_VALIDATION_TEST_CPU
            .lock()
            .expect("certificate validation fixture scheduling lock");
        let (cert, _) = crate::tests::make_test_cert_2048();
        let root = tempfile::tempdir()?;
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(
                root.checked_add(opcua_types::ContextOwned::DEFAULT_ALLOCATION_BYTES)
                    .expect("test quota total"),
            )
            .expect("test budget admission")
        };
        let store = CertificateStore::new(root.path(), budget.clone());
        store.ensure_pki_path()?;
        store.store_trusted_cert(&cert)?;
        let exhausted = budget
            .reserve(budget.limit() - budget.used_bytes())
            .ok_or("fixture fills original budget")?;
        let error = store
            .validate_application_instance_cert(
                &cert,
                crate::SecurityPolicy::Basic256Sha256,
                None,
                None,
            )
            .expect_err("full original domain denies validation before material decode");
        assert_eq!(error.status(), StatusCode::BadEncodingLimitsExceeded);
        assert_eq!(budget.used_bytes(), budget.limit());
        drop(exhausted);
        store.validate_application_instance_cert(
            &cert,
            crate::SecurityPolicy::Basic256Sha256,
            None,
            None,
        )?;
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }

    /// Production overload remains a non-waiting typed refusal with same-domain recovery.
    #[test]
    fn occupied_validation_cpu_refuses_before_material_allocation_and_recovers(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let _fixture_cpu = crate::tests::CERTIFICATE_VALIDATION_TEST_CPU
            .lock()
            .expect("certificate validation fixture scheduling lock");
        let (cert, _) = crate::tests::make_test_cert_2048();
        let root = tempfile::tempdir()?;
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(
                root.checked_add(opcua_types::ContextOwned::DEFAULT_ALLOCATION_BYTES)
                    .expect("test quota total"),
            )
            .expect("test budget admission")
        };
        let store = CertificateStore::new(root.path(), budget.clone());
        store.ensure_pki_path()?;
        store.store_trusted_cert(&cert)?;
        let occupied = VALIDATION_CPU
            .lock()
            .map_err(|_| std::io::Error::other("production validation CPU lock poisoned"))?;
        let error = store
            .validate_application_instance_cert(
                &cert,
                crate::SecurityPolicy::Basic256Sha256,
                None,
                None,
            )
            .expect_err("occupied production CPU must refuse without waiting");
        assert_eq!(error.status(), StatusCode::BadResourceUnavailable);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        drop(occupied);
        store.validate_application_instance_cert(
            &cert,
            crate::SecurityPolicy::Basic256Sha256,
            None,
            None,
        )?;
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }

    /// The ordinary reference encoder and independent OpenSSL checks supply this corpus.
    #[test]
    #[ignore = "requires the pinned independently verified PKI path/CRL corpus"]
    fn independent_certificate_chain_usage_revocation_and_name_matrix(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let _fixture_cpu = crate::tests::CERTIFICATE_VALIDATION_TEST_CPU
            .lock()
            .expect("certificate validation fixture scheduling lock");
        let fixture = std::path::PathBuf::from(std::env::var("NG_OPCUA_PKI_REFERENCE_CASES")?);
        for (
            name,
            leaf,
            root_name,
            intermediate,
            root_crl,
            leaf_crl,
            trusted_leaf,
            trusted_root,
            host,
            uri,
            expected,
        ) in [
            (
                "valid-root-trust",
                "leaf",
                "root",
                true,
                "root-good-crl",
                "intermediate-good-crl",
                false,
                true,
                "localhost",
                "urn:ng:uc07:role-reference",
                None,
            ),
            (
                "valid-leaf-trust-full-chain",
                "leaf",
                "root",
                true,
                "root-good-crl",
                "intermediate-good-crl",
                true,
                false,
                "localhost",
                "urn:ng:uc07:role-reference",
                None,
            ),
            (
                "valid-SAN-order",
                "leaf-san-reordered",
                "root",
                true,
                "root-good-crl",
                "intermediate-good-crl",
                false,
                true,
                "localhost",
                "urn:ng:uc07:role-reference",
                None,
            ),
            (
                "invalid-signature",
                "leaf-bad-signature",
                "root",
                true,
                "root-good-crl",
                "intermediate-good-crl",
                false,
                true,
                "localhost",
                "urn:ng:uc07:role-reference",
                Some(StatusCode::BadCertificateInvalid),
            ),
            (
                "invalid-root-signature",
                "leaf",
                "root-bad-signature",
                true,
                "root-good-crl",
                "intermediate-good-crl",
                false,
                true,
                "localhost",
                "urn:ng:uc07:role-reference",
                Some(StatusCode::BadCertificateInvalid),
            ),
            (
                "expired-leaf",
                "leaf-expired",
                "root",
                true,
                "root-good-crl",
                "intermediate-good-crl",
                false,
                true,
                "localhost",
                "urn:ng:uc07:role-reference",
                Some(StatusCode::BadCertificateTimeInvalid),
            ),
            (
                "future-leaf",
                "leaf-future",
                "root",
                true,
                "root-good-crl",
                "intermediate-good-crl",
                false,
                true,
                "localhost",
                "urn:ng:uc07:role-reference",
                Some(StatusCode::BadCertificateTimeInvalid),
            ),
            (
                "expired-root",
                "leaf",
                "root-expired",
                true,
                "root-good-crl",
                "intermediate-good-crl",
                false,
                true,
                "localhost",
                "urn:ng:uc07:role-reference",
                Some(StatusCode::BadCertificateTimeInvalid),
            ),
            (
                "missing-EKU",
                "leaf-no-eku",
                "root",
                true,
                "root-good-crl",
                "intermediate-good-crl",
                false,
                true,
                "localhost",
                "urn:ng:uc07:role-reference",
                Some(StatusCode::BadCertificateUseNotAllowed),
            ),
            (
                "wrong-EKU",
                "leaf-wrong-eku",
                "root",
                true,
                "root-good-crl",
                "intermediate-good-crl",
                false,
                true,
                "localhost",
                "urn:ng:uc07:role-reference",
                Some(StatusCode::BadCertificateUseNotAllowed),
            ),
            (
                "wrong-KU",
                "leaf-wrong-usage",
                "root",
                true,
                "root-good-crl",
                "intermediate-good-crl",
                false,
                true,
                "localhost",
                "urn:ng:uc07:role-reference",
                Some(StatusCode::BadCertificateUseNotAllowed),
            ),
            (
                "untrusted-chain",
                "leaf",
                "root",
                true,
                "root-good-crl",
                "intermediate-good-crl",
                false,
                false,
                "localhost",
                "urn:ng:uc07:role-reference",
                Some(StatusCode::BadCertificateUntrusted),
            ),
            (
                "missing-issuer",
                "leaf",
                "root",
                false,
                "root-good-crl",
                "intermediate-good-crl",
                false,
                true,
                "localhost",
                "urn:ng:uc07:role-reference",
                Some(StatusCode::BadCertificateChainIncomplete),
            ),
            (
                "missing-CRL",
                "leaf",
                "root",
                true,
                "",
                "",
                false,
                true,
                "localhost",
                "urn:ng:uc07:role-reference",
                Some(StatusCode::BadCertificateRevocationUnknown),
            ),
            (
                "revoked-leaf",
                "leaf",
                "root",
                true,
                "root-good-crl",
                "intermediate-revoked-leaf-crl",
                false,
                true,
                "localhost",
                "urn:ng:uc07:role-reference",
                Some(StatusCode::BadCertificateRevoked),
            ),
            (
                "revoked-intermediate",
                "leaf",
                "root",
                true,
                "root-revoked-intermediate-crl",
                "intermediate-good-crl",
                false,
                true,
                "localhost",
                "urn:ng:uc07:role-reference",
                Some(StatusCode::BadCertificateRevoked),
            ),
            (
                "expired-CRL",
                "leaf",
                "root",
                true,
                "root-good-crl",
                "intermediate-expired-crl",
                false,
                true,
                "localhost",
                "urn:ng:uc07:role-reference",
                Some(StatusCode::BadCertificateRevocationUnknown),
            ),
            (
                "future-CRL",
                "leaf",
                "root",
                true,
                "root-good-crl",
                "intermediate-future-crl",
                false,
                true,
                "localhost",
                "urn:ng:uc07:role-reference",
                Some(StatusCode::BadCertificateRevocationUnknown),
            ),
            (
                "invalid-CRL-signature",
                "leaf",
                "root",
                true,
                "root-good-crl",
                "intermediate-bad-signature-crl",
                false,
                true,
                "localhost",
                "urn:ng:uc07:role-reference",
                Some(StatusCode::BadCertificateInvalid),
            ),
            (
                "wrong-host",
                "leaf",
                "root",
                true,
                "root-good-crl",
                "intermediate-good-crl",
                false,
                true,
                "wrong.invalid",
                "urn:ng:uc07:role-reference",
                Some(StatusCode::BadCertificateHostNameInvalid),
            ),
            (
                "wrong-URI",
                "leaf",
                "root",
                true,
                "root-good-crl",
                "intermediate-good-crl",
                false,
                true,
                "localhost",
                "urn:ng:wrong",
                Some(StatusCode::BadCertificateUriInvalid),
            ),
        ] {
            let directory = tempfile::tempdir()?;
            let budget = {
                let root = ByteBudget::control_bytes().expect("test root layout");
                ByteBudget::try_new(
                    root.checked_add(opcua_types::ContextOwned::DEFAULT_ALLOCATION_BYTES)
                        .expect("test quota total"),
                )
                .expect("test budget admission")
            };
            let store = CertificateStore::new(directory.path(), budget.clone());
            store.ensure_pki_path()?;
            fs::create_dir(directory.path().join("issuers"))?;
            fs::create_dir(directory.path().join("crl"))?;
            let cert = X509::from_der(
                &fs::read(fixture.join(format!("{leaf}.der")))?,
                DecodeScope::new(&budget),
            )?;
            let root_bytes = fs::read(fixture.join(format!("{root_name}.der")))?;
            if trusted_root {
                store
                    .store_trusted_cert(&X509::from_der(&root_bytes, DecodeScope::new(&budget))?)?;
            } else {
                fs::write(directory.path().join("issuers/root.der"), root_bytes)?;
            }
            if trusted_leaf {
                store.store_trusted_cert(&cert)?;
            }
            if intermediate {
                fs::copy(
                    fixture.join("intermediate.der"),
                    directory.path().join("issuers/intermediate.der"),
                )?;
            }
            for (source, destination) in [(root_crl, "root.der"), (leaf_crl, "intermediate.der")] {
                if !source.is_empty() {
                    fs::copy(
                        fixture.join(format!("{source}.der")),
                        directory.path().join("crl").join(destination),
                    )?;
                }
            }
            let retained_certificate_bytes = budget.used_bytes();
            assert!(retained_certificate_bytes > cert.as_der().len());
            let result = store.validate_application_instance_cert(
                &cert,
                crate::SecurityPolicy::Basic256Sha256,
                Some(host),
                Some(uri),
            );
            assert_eq!(
                result.as_ref().err().map(Error::status),
                expected,
                "{name}: {result:?}"
            );
            assert_eq!(
                budget.used_bytes(),
                retained_certificate_bytes,
                "{name}: temporary validation credit leaked"
            );
            drop(cert);
            assert_eq!(
                budget.used_bytes(),
                ByteBudget::control_bytes().expect("root layout"),
                "{name}: final certificate owner credit leaked"
            );
            println!(
                "PKI_REFERENCE_CASE name={name} status={:?}",
                result.as_ref().err().map(Error::status)
            );
        }
        Ok(())
    }
}
