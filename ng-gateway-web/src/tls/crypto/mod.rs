//! Managed authority and leaf compilation uses borrowed secret DER and explicit AWS-LC.

use super::{
    store::{Purpose, RecordId, Stamp, Store},
    Context, Error, Result,
};
use crate::tls::store as tls_store;
use aws_lc_rs::{
    pkcs8::Document as Pkcs8Document,
    rand::SystemRandom,
    signature::{self, EcdsaKeyPair, KeyPair, UnparsedPublicKey},
};
use ng_gateway_domain::{
    domain::resource_quota::web_tls::WebTlsPemFootprint,
    settings::{ManagedTls, ProvidedTls, TlsPemLimits, TlsWorkLimits},
};
use ng_gateway_pki::pem::{Block, Document, Kind, Limits, Role};
use pem_rfc7468::LineEnding;
use rcgen::{
    BasicConstraints, CertificateParams, DistinguishedName, DnType, Error as RcgenError,
    ExtendedKeyUsagePurpose, IsCa, Issuer, KeyUsagePurpose, PublicKeyData, SignatureAlgorithm,
    SigningKey, PKCS_ECDSA_P256_SHA256,
};
use rustls::{
    crypto::aws_lc_rs::sign,
    pki_types::{CertificateDer, PrivateKeyDer},
    sign::CertifiedKey,
    SignatureAlgorithm as TlsSignatureAlgorithm,
};
use sha2::{Digest, Sha256};
use std::{
    mem,
    net::IpAddr,
    path::Path,
    result::Result as GenericResult,
    time::{SystemTime, UNIX_EPOCH},
};
use time::OffsetDateTime;
use x509_parser::{
    der_parser::asn1_rs::oid, extensions::GeneralName, parse_x509_certificate,
    public_key::PublicKey,
};
use zeroize::Zeroizing;

/// Only an immutable certificate/key generation is returned to the resolver owner.
pub(super) struct Compiled {
    pub(super) key: CertifiedKey,
    pub(super) starts: i64,
    pub(super) expires: i64,
    pub(super) footprint: WebTlsPemFootprint,
    pub(super) signer_bytes: usize,
}

impl Compiled {
    fn with_authority(mut self, authority: &Authority) -> Self {
        self.footprint = self.footprint.merge(authority.footprint);
        self
    }
}

struct SecretDer {
    bytes: Zeroizing<Vec<u8>>,
    kind: Kind,
}
impl TryFrom<Block<'_>> for SecretDer {
    type Error = Error;

    fn try_from(block: Block<'_>) -> Result<Self> {
        let kind = block.kind();
        let mut bytes = Zeroizing::new(Vec::new());
        bytes
            .try_reserve_exact(block.decoded_len())
            .map_err(|_| Error::Capacity)?;
        bytes.resize(block.decoded_len(), 0);
        block.decode_into(&mut bytes)?;
        Ok(Self { bytes, kind })
    }
}

impl SecretDer {
    fn borrowed(&self) -> Result<PrivateKeyDer<'_>> {
        match self.kind {
            Kind::Pkcs8PrivateKey => Ok(PrivateKeyDer::Pkcs8(self.bytes.as_slice().into())),
            Kind::Pkcs1PrivateKey => Ok(PrivateKeyDer::Pkcs1(self.bytes.as_slice().into())),
            Kind::Sec1PrivateKey => Ok(PrivateKeyDer::Sec1(self.bytes.as_slice().into())),
            _ => Err(Error::Invalid("private key role")),
        }
    }
}

fn limits(p: TlsPemLimits, blocks: usize) -> Limits {
    Limits {
        encoded_bytes: p.max_encoded_bytes,
        decoded_block_bytes: p.max_der_block_bytes,
        decoded_total_bytes: p.max_der_total_bytes,
        blocks,
    }
}
/// The backing of the installed application-owned DER chain.
struct CertificateChain {
    der: Vec<CertificateDer<'static>>,
    backing: usize,
}

impl CertificateChain {
    fn with_capacity(entries: usize) -> Result<Self> {
        let mut der = Vec::new();
        der.try_reserve_exact(entries)
            .map_err(|_| Error::Capacity)?;
        let backing = der.capacity() * mem::size_of::<CertificateDer<'static>>();
        Ok(Self { der, backing })
    }

    fn decode(&mut self, block: Block<'_>) -> Result<()> {
        let mut bytes = Vec::new();
        bytes
            .try_reserve_exact(block.decoded_len())
            .map_err(|_| Error::Capacity)?;
        bytes.resize(block.decoded_len(), 0);
        block.decode_into(&mut bytes)?;
        self.backing = self
            .backing
            .checked_add(bytes.capacity())
            .ok_or(Error::Capacity)?;
        self.der.push(CertificateDer::from(bytes));
        Ok(())
    }
}

struct Bundle {
    chain: CertificateChain,
    key: SecretDer,
    footprint: WebTlsPemFootprint,
}
impl Bundle {
    fn parse(input: &[u8], p: TlsPemLimits, max_certificates: usize) -> Result<Self> {
        let doc = Document::parse(
            input,
            Role::Identity,
            limits(p, max_certificates.checked_add(1).ok_or(Error::Capacity)?),
        )?;
        let mut chain = CertificateChain::with_capacity(doc.block_count().saturating_sub(1))?;
        let mut key = None;
        let mut largest = 0;
        for block in doc.blocks() {
            let block = block?;
            largest = largest.max(block.decoded_len());
            if block.kind() == Kind::Certificate {
                chain.decode(block)?;
            } else {
                key = Some(SecretDer::try_from(block)?);
            }
        }
        let footprint = WebTlsPemFootprint {
            encoded_bytes: input.len().into(),
            der_block_bytes: largest.into(),
            der_total_bytes: doc.decoded_len().into(),
            certificates: chain.der.len().into(),
        };
        Ok(Self {
            chain,
            key: key.ok_or(Error::Invalid("identity private key absent"))?,
            footprint,
        })
    }
    fn compile(self, admission: TlsWorkLimits) -> Result<Compiled> {
        let Self {
            chain,
            key,
            footprint,
        } = self;
        let signing_key = sign::any_supported_type(&key.borrowed()?)?;
        // The provider owns the imported key. Retire the decoded secret before X.509 work.
        drop(key);
        let (starts, expires) = chain_validity(&chain.der, false)?;
        let certified = CertifiedKey::new(chain.der, signing_key);
        certified.keys_match()?;
        // Decoding is covered by the material lease. Check the separate identity
        // lease before publishing a generation or committing a managed leaf.
        if chain.backing > admission.identity_bytes {
            return Err(Error::IdentityCapacity);
        }
        let signer_bytes = admission.signer_bytes.max(signer_reservation(&certified)?);
        Ok(Compiled {
            key: certified,
            starts,
            expires,
            footprint,
            signer_bytes,
        })
    }
}

/// Select an admission class for the matched key in the pinned AWS-LC provider.
/// RSA uses the modulus size classes. ML-DSA uses the certificate's public-key
/// identifier from RFC 9881 because Rustls reports these signing keys as Unknown.
fn signer_reservation(key: &CertifiedKey) -> Result<usize> {
    let algorithm = key.key.algorithm();
    if matches!(
        algorithm,
        TlsSignatureAlgorithm::ECDSA | TlsSignatureAlgorithm::ED25519
    ) {
        return Ok(0);
    }
    let (_, leaf) = parse_x509_certificate(key.end_entity_cert()?.as_ref())
        .map_err(|_| Error::Invalid("TLS leaf certificate DER"))?;
    let public_key = leaf.public_key();
    if algorithm == TlsSignatureAlgorithm::RSA {
        let PublicKey::RSA(public) = public_key
            .parsed()
            .map_err(|_| Error::Invalid("matched RSA public key"))?
        else {
            return Err(Error::Invalid("matched RSA key algorithm"));
        };
        let modulus = public.modulus.strip_prefix(&[0]).unwrap_or(public.modulus);
        if !(256..=1024).contains(&modulus.len()) {
            return Err(Error::Invalid("matched RSA modulus size"));
        }
        return Ok(modulus.len().next_power_of_two() * 64);
    }
    const ML_DSA_44: &[u8] = &oid!(raw 2.16.840.1.101.3.4.3.17);
    const ML_DSA_65: &[u8] = &oid!(raw 2.16.840.1.101.3.4.3.18);
    const ML_DSA_87: &[u8] = &oid!(raw 2.16.840.1.101.3.4.3.19);
    match public_key.algorithm.algorithm.as_bytes() {
        ML_DSA_44 | ML_DSA_65 => Ok(8 * 1024),
        ML_DSA_87 => Ok(16 * 1024),
        _ => Err(Error::Invalid("unsupported TLS signer reservation profile")),
    }
}

/// A vetted native key signs rcgen input without retaining rcgen's serialized secret copy.
struct ManagedSigner(EcdsaKeyPair);
impl ManagedSigner {
    fn parse(bytes: &[u8]) -> Result<Self> {
        EcdsaKeyPair::from_pkcs8(&signature::ECDSA_P256_SHA256_ASN1_SIGNING, bytes)
            .map(Self)
            .map_err(|_| Error::Invalid("managed P256 key"))
    }
}
impl PublicKeyData for ManagedSigner {
    fn der_bytes(&self) -> &[u8] {
        self.0.public_key().as_ref()
    }
    fn algorithm(&self) -> &'static SignatureAlgorithm {
        &PKCS_ECDSA_P256_SHA256
    }
}
impl SigningKey for ManagedSigner {
    fn sign(&self, message: &[u8]) -> GenericResult<Vec<u8>, RcgenError> {
        self.0
            .sign(&SystemRandom::new(), message)
            .map(|s| s.as_ref().to_vec())
            .map_err(|_| RcgenError::RingUnspecified)
    }
}

fn now() -> Result<i64> {
    i64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|_| Error::Invalid("system clock"))?
            .as_secs(),
    )
    .map_err(|_| Error::Invalid("system clock range"))
}
fn times(seconds: u64) -> Result<(OffsetDateTime, OffsetDateTime)> {
    let current = now()?;
    let duration = i64::try_from(seconds).map_err(|_| Error::Invalid("certificate lifetime"))?;
    let end = current
        .checked_add(duration)
        .ok_or(Error::Invalid("certificate lifetime"))?;
    Ok((
        OffsetDateTime::from_unix_timestamp(current.saturating_sub(60))
            .map_err(|_| Error::Invalid("certificate time"))?,
        OffsetDateTime::from_unix_timestamp(end).map_err(|_| Error::Invalid("certificate time"))?,
    ))
}

fn chain_validity(chain: &[CertificateDer<'_>], authority: bool) -> Result<(i64, i64)> {
    if chain.is_empty() {
        return Err(Error::Invalid("certificate chain absent"));
    }
    let mut starts = i64::MIN;
    let mut expires = i64::MAX;
    for (index, der) in chain.iter().enumerate() {
        let (rest, cert) =
            parse_x509_certificate(der.as_ref()).map_err(|_| Error::Invalid("certificate DER"))?;
        if !rest.is_empty() {
            return Err(Error::Invalid("trailing certificate DER"));
        }
        if index == 0 {
            if cert.is_ca() != authority {
                return Err(Error::Invalid("certificate identity role"));
            }
            if !authority {
                if let Some(usage) = cert
                    .extended_key_usage()
                    .map_err(|_| Error::Invalid("certificate usages"))?
                {
                    if !usage.value.server_auth {
                        return Err(Error::Invalid("certificate lacks serverAuth"));
                    }
                }
            } else {
                let usage = cert
                    .key_usage()
                    .map_err(|_| Error::Invalid("authority usages"))?
                    .ok_or(Error::Invalid("authority key usage absent"))?;
                if !usage.value.key_cert_sign() {
                    return Err(Error::Invalid("authority cannot sign certificates"));
                }
            }
        }
        starts = starts.max(cert.validity().not_before.timestamp());
        expires = expires.min(cert.validity().not_after.timestamp());
    }
    Ok((starts, expires))
}

fn encode_bundle(
    certificates: &[&[u8]],
    private: &[u8],
    p: TlsPemLimits,
) -> Result<Zeroizing<Vec<u8>>> {
    let ending = LineEnding::LF;
    let mut total = pem_rfc7468::encoded_len("PRIVATE KEY", ending, private)
        .map_err(|_| Error::Invalid("private PEM length"))?;
    for certificate in certificates {
        total = total
            .checked_add(
                pem_rfc7468::encoded_len("CERTIFICATE", ending, certificate)
                    .map_err(|_| Error::Invalid("certificate PEM length"))?,
            )
            .ok_or(Error::Capacity)?;
    }
    if total > p.max_encoded_bytes {
        return Err(Error::PemEncodedLimit);
    }
    let mut output = Zeroizing::new(Vec::new());
    output
        .try_reserve_exact(total)
        .map_err(|_| Error::Capacity)?;
    output.resize(total, 0);
    let mut offset = 0;
    for certificate in certificates {
        let len = pem_rfc7468::encoded_len("CERTIFICATE", ending, certificate)
            .map_err(|_| Error::Capacity)?;
        pem_rfc7468::encode(
            "CERTIFICATE",
            ending,
            certificate,
            &mut output[offset..offset + len],
        )
        .map_err(|_| Error::Invalid("certificate PEM encoding"))?;
        offset += len;
    }
    pem_rfc7468::encode("PRIVATE KEY", ending, private, &mut output[offset..])
        .map_err(|_| Error::Invalid("private PEM encoding"))?;
    Ok(output)
}
fn generated_key() -> Result<Pkcs8Document> {
    EcdsaKeyPair::generate_pkcs8(
        &signature::ECDSA_P256_SHA256_ASN1_SIGNING,
        &SystemRandom::new(),
    )
    .map_err(|_| Error::Invalid("native managed key generation"))
}

fn create_authority(p: &ManagedTls, context: &Context) -> Result<Zeroizing<Vec<u8>>> {
    context.check()?;
    let private = generated_key()?;
    let key = ManagedSigner::parse(private.as_ref())?;
    let mut params = CertificateParams::default();
    params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
    params.distinguished_name = DistinguishedName::new();
    params
        .distinguished_name
        .push(DnType::CommonName, "NG Gateway Web Authority");
    let (start, end) = times(p.authority_valid_seconds)?;
    params.not_before = start;
    params.not_after = end;
    let certificate = params.self_signed(&key)?;
    context.check()?;
    encode_bundle(
        &[certificate.der().as_ref()],
        private.as_ref(),
        p.pem_limits,
    )
}

struct Authority {
    certificate: CertificateDer<'static>,
    key: ManagedSigner,
    starts: i64,
    expires: i64,
    footprint: WebTlsPemFootprint,
}
impl Authority {
    fn parse(input: &[u8], p: TlsPemLimits) -> Result<Self> {
        let Bundle {
            chain:
                CertificateChain {
                    der: mut certificates,
                    ..
                },
            key: secret,
            footprint,
        } = Bundle::parse(input, p, 1)?;
        if certificates.len() != 1 || secret.kind != Kind::Pkcs8PrivateKey {
            return Err(Error::Invalid("managed authority format"));
        }
        let (starts, expires) = chain_validity(&certificates, true)?;
        let current = now()?;
        if current < starts || current >= expires {
            return Err(Error::Invalid("authority time admission"));
        }
        let key = ManagedSigner::parse(&secret.bytes)?;
        drop(secret);
        let certificate = certificates
            .pop()
            .ok_or(Error::Invalid("authority certificate"))?;
        let (rest, parsed) = parse_x509_certificate(certificate.as_ref())
            .map_err(|_| Error::Invalid("authority DER"))?;
        if !rest.is_empty()
            || parsed.subject() != parsed.issuer()
            || &*parsed.public_key().subject_public_key.data != key.0.public_key().as_ref()
        {
            return Err(Error::Invalid("authority subject or key mismatch"));
        }
        UnparsedPublicKey::new(
            &signature::ECDSA_P256_SHA256_ASN1,
            key.0.public_key().as_ref(),
        )
        .verify(
            parsed.tbs_certificate.as_ref(),
            parsed.signature_value.data.as_ref(),
        )
        .map_err(|_| Error::Invalid("authority signature"))?;
        Ok(Self {
            certificate,
            key,
            starts,
            expires,
            footprint,
        })
    }
    fn leaf(&self, p: &ManagedTls, context: &Context) -> Result<Zeroizing<Vec<u8>>> {
        context.check()?;
        let (start, end) = times(p.leaf_valid_seconds)?;
        let start = start.max(
            OffsetDateTime::from_unix_timestamp(self.starts)
                .map_err(|_| Error::Invalid("authority start"))?,
        );
        let authority_end = OffsetDateTime::from_unix_timestamp(self.expires)
            .map_err(|_| Error::Invalid("authority expiry"))?;
        let end = end.min(authority_end);
        if start >= end || now()? >= end.unix_timestamp() {
            return Err(Error::Invalid("authority cannot admit a valid leaf"));
        }
        if end == authority_end {
            tracing::warn!(expires=self.expires, "Web TLS leaf reaches the committed authority expiry; explicit trust replacement is required before expiry");
        }
        let private = generated_key()?;
        let key = ManagedSigner::parse(private.as_ref())?;
        let names = p
            .dns_names
            .iter()
            .chain(&p.ip_addresses)
            .cloned()
            .collect::<Vec<_>>();
        let mut params = CertificateParams::new(names)?;
        params.not_before = start;
        params.not_after = end;
        params.use_authority_key_identifier_extension = true;
        params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
        params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
        let issuer = Issuer::from_ca_cert_der(&self.certificate, &self.key)?;
        let certificate = params.signed_by(&key, &issuer)?;
        context.check()?;
        encode_bundle(
            &[certificate.der().as_ref(), self.certificate.as_ref()],
            private.as_ref(),
            p.pem_limits,
        )
    }
    fn validate_leaf(
        &self,
        chain: &[CertificateDer<'_>],
        policy: Option<&ManagedTls>,
    ) -> Result<()> {
        if chain.len() != 2 || chain[1].as_ref() != self.certificate.as_ref() {
            return Err(Error::Invalid("managed authority binding"));
        }
        let (rest, leaf) = parse_x509_certificate(chain[0].as_ref())
            .map_err(|_| Error::Invalid("managed leaf DER"))?;
        let (_, authority) = parse_x509_certificate(self.certificate.as_ref())
            .map_err(|_| Error::Invalid("authority DER"))?;
        if !rest.is_empty() || leaf.issuer() != authority.subject() {
            return Err(Error::Invalid("managed leaf issuer"));
        }
        UnparsedPublicKey::new(
            &signature::ECDSA_P256_SHA256_ASN1,
            self.key.0.public_key().as_ref(),
        )
        .verify(
            leaf.tbs_certificate.as_ref(),
            leaf.signature_value.data.as_ref(),
        )
        .map_err(|_| Error::Invalid("managed leaf signature"))?;
        let Some(p) = policy else {
            return Ok(());
        };
        let names = leaf
            .subject_alternative_name()
            .map_err(|_| Error::Invalid("managed leaf names"))?
            .ok_or(Error::Invalid("managed leaf SAN absent"))?;
        if names.value.general_names.len() != p.dns_names.len() + p.ip_addresses.len() {
            return Err(Error::Invalid("managed leaf SAN count"));
        }
        for name in &p.dns_names {
            if !names.value.general_names.iter().any(
                |value| matches!(value,GeneralName::DNSName(dns)if dns.eq_ignore_ascii_case(name)),
            ) {
                return Err(Error::Invalid("managed DNS name mismatch"));
            }
        }
        for address in &p.ip_addresses {
            let ip = address
                .parse::<IpAddr>()
                .map_err(|_| Error::Invalid("managed IP address"))?;
            let raw = match ip {
                IpAddr::V4(ip) => ip.octets().to_vec(),
                IpAddr::V6(ip) => ip.octets().to_vec(),
            };
            if !names
                .value
                .general_names
                .iter()
                .any(|value| matches!(value,GeneralName::IPAddress(bytes)if *bytes==raw))
            {
                return Err(Error::Invalid("managed IP mismatch"));
            }
        }
        Ok(())
    }
}

pub(super) fn policy_fingerprint(p: &ManagedTls) -> RecordId {
    let mut hash = Sha256::new();
    hash.update(b"NG-WEB-TLS-POLICY-1\0");
    for values in [&p.dns_names, &p.ip_addresses] {
        hash.update((values.len() as u64).to_be_bytes());
        for value in values {
            hash.update((value.len() as u64).to_be_bytes());
            hash.update(value.as_bytes());
        }
    }
    hash.update(p.leaf_valid_seconds.to_be_bytes());
    hash.update(p.renew_before_seconds.to_be_bytes());
    RecordId(hash.finalize().into())
}
fn record_buffer(p: TlsPemLimits) -> Result<Zeroizing<Vec<u8>>> {
    let size = p
        .max_encoded_bytes
        .checked_add(161)
        .ok_or(Error::Capacity)?;
    let mut out = Zeroizing::new(Vec::new());
    out.try_reserve_exact(size).map_err(|_| Error::Capacity)?;
    out.resize(size, 0);
    Ok(out)
}

/// The real store lock moves with this serialized native worker state.
pub(super) struct ManagedState {
    store: Store,
    authority: RecordId,
    current: RecordId,
    /// Leaf acknowledged by the resolver after installation.
    published: Option<RecordId>,
    generation: u64,
    pub(super) expires: i64,
}
impl ManagedState {
    /// Acknowledge the current durable leaf after the resolver installs its compiled identity.
    pub(super) fn mark_published(&mut self) {
        self.published = Some(self.current);
    }

    /// End the serialized store ownership before reporting supervisor retirement.
    pub(super) fn retire(self) -> Result<()> {
        self.store.retire()
    }

    pub(super) fn open(p: &ManagedTls, context: &Context) -> Result<(Self, Compiled)> {
        let mut store = Store::open(Path::new(&p.store), p.pem_limits.max_encoded_bytes, context)?;
        let mut buffer = record_buffer(p.pem_limits)?;
        let authority_record =
            match store.read_into(Purpose::Authority, false, &mut buffer, context)? {
                Some(record) => record,
                None => match store.read_into(Purpose::Authority, true, &mut buffer, context)? {
                    Some(record) => {
                        Authority::parse(record.payload, p.pem_limits)?;
                        let id = store.publish(record.stamp, record.payload, context)?;
                        let _ = id;
                        store
                            .read_into(Purpose::Authority, false, &mut buffer, context)?
                            .ok_or(Error::Invalid("recovered authority absent"))?
                    }
                    None => {
                        let payload = create_authority(p, context)?;
                        Authority::parse(&payload, p.pem_limits)?;
                        store.publish(Stamp::authority(), &payload, context)?;
                        store
                            .read_into(Purpose::Authority, false, &mut buffer, context)?
                            .ok_or(Error::Invalid("published authority absent"))?
                    }
                },
            };
        let authority_id = authority_record.id;
        let authority = Authority::parse(authority_record.payload, p.pem_limits)?;
        drop(buffer);
        let current = {
            let mut leaf_buffer = record_buffer(p.pem_limits)?;
            match store.read_into(Purpose::Identity, false, &mut leaf_buffer, context)? {
                Some(record) => {
                    if record.stamp.authority != authority_id {
                        return Err(Error::Invalid("leaf authority changed"));
                    }
                    let bundle =
                        Bundle::parse(record.payload, p.pem_limits, p.pem_limits.max_certificates)?;
                    Some((record.id, record.stamp, bundle))
                }
                None => None,
            }
        };
        let policy = policy_fingerprint(p);
        let mut state = Self {
            store,
            authority: authority_id,
            current: current.as_ref().map_or(RecordId::ZERO, |(id, _, _)| *id),
            published: None,
            generation: current.as_ref().map_or(0, |(_, stamp, _)| stamp.generation),
            expires: 0,
        };
        if let Some((_, stamp, bundle)) = current {
            authority.validate_leaf(
                &bundle.chain.der,
                if stamp.policy == policy {
                    Some(p)
                } else {
                    None
                },
            )?;
            let compiled = bundle.compile(p.work_limits)?;
            state.expires = compiled.expires;
            let current_time = now()?;
            if stamp.policy == policy
                && compiled.starts <= current_time
                && compiled.expires > current_time
                && (compiled.expires == authority.expires
                    || compiled.expires - current_time
                        > i64::try_from(p.renew_before_seconds)
                            .map_err(|_| Error::Invalid("renewal interval"))?)
            {
                return Ok((state, compiled.with_authority(&authority)));
            }
        }
        let compiled = state.issue(p, &authority, context)?;
        Ok((state, compiled))
    }
    fn issue(
        &mut self,
        p: &ManagedTls,
        authority: &Authority,
        context: &Context,
    ) -> Result<Compiled> {
        let payload = authority.leaf(p, context)?;
        let bundle = Bundle::parse(&payload, p.pem_limits, p.pem_limits.max_certificates)?;
        authority.validate_leaf(&bundle.chain.der, Some(p))?;
        let compiled = bundle.compile(p.work_limits)?.with_authority(authority);
        let generation = self
            .generation
            .checked_add(1)
            .ok_or(Error::Invalid("leaf generation overflow"))?;
        let stamp = Stamp {
            purpose: Purpose::Identity,
            generation,
            previous: self.current,
            authority: self.authority,
            policy: policy_fingerprint(p),
        };
        let id = self.store.publish(stamp, &payload, context)?;
        drop(payload);
        context.check()?;
        self.current = id;
        self.generation = generation;
        self.expires = compiled.expires;
        Ok(compiled)
    }
    pub(super) fn renew(
        mut self,
        p: &ManagedTls,
        context: &Context,
    ) -> (Self, Result<Option<Compiled>>) {
        let result = (|| -> Result<Option<Compiled>> {
            let mut bytes = record_buffer(p.pem_limits)?;
            let authority = self
                .store
                .read_into(Purpose::Authority, false, &mut bytes, context)?
                .ok_or(Error::Invalid("authority disappeared"))?;
            if authority.id != self.authority {
                return Err(Error::Invalid("authority replaced"));
            }
            let key = Authority::parse(authority.payload, p.pem_limits)?;
            drop(bytes);
            let (id, stamp, adopted) = {
                let mut leaf = record_buffer(p.pem_limits)?;
                let actual = self
                    .store
                    .read_into(Purpose::Identity, false, &mut leaf, context)?
                    .ok_or(Error::Invalid("current identity disappeared"))?;
                if actual.stamp.authority != self.authority {
                    return Err(Error::Invalid("current authority changed"));
                }
                let adopted = (actual.id != self.current || Some(actual.id) != self.published)
                    .then(|| {
                        Bundle::parse(actual.payload, p.pem_limits, p.pem_limits.max_certificates)
                    })
                    .transpose()?;
                (actual.id, actual.stamp, adopted)
            };
            let policy = policy_fingerprint(p);
            if let Some(bundle) = adopted {
                key.validate_leaf(
                    &bundle.chain.der,
                    if stamp.policy == policy {
                        Some(p)
                    } else {
                        None
                    },
                )?;
                let compiled = bundle.compile(p.work_limits)?;
                self.store.confirm_current(Purpose::Identity, id, context)?;
                self.current = id;
                self.generation = stamp.generation;
                self.expires = compiled.expires;
                if stamp.policy == policy && compiled.starts <= now()? && compiled.expires > now()?
                {
                    return Ok(Some(compiled.with_authority(&key)));
                }
            }
            let current_time = now()?;
            if stamp.policy == policy
                && self.expires > current_time
                && (self.expires == key.expires
                    || self.expires - current_time
                        > i64::try_from(p.renew_before_seconds)
                            .map_err(|_| Error::Invalid("renewal interval"))?)
            {
                return Ok(None);
            }
            self.issue(p, &key, context).map(Some)
        })();
        (self, result)
    }
}

pub(super) fn provided(p: &ProvidedTls, context: &Context) -> Result<Compiled> {
    let mut cert = record_buffer(p.pem_limits)?;
    let certificate = tls_store::read_original(
        Path::new(&p.certificate),
        false,
        &mut cert,
        p.pem_limits.max_encoded_bytes,
        context,
    )?;
    let doc = Document::parse(
        certificate,
        Role::Certificates,
        limits(p.pem_limits, p.pem_limits.max_certificates),
    )?;
    let mut chain = CertificateChain::with_capacity(doc.block_count())?;
    let mut largest = 0;
    for block in doc.blocks() {
        let block = block?;
        largest = largest.max(block.decoded_len());
        chain.decode(block)?;
    }
    let certificates_footprint = WebTlsPemFootprint {
        encoded_bytes: certificate.len().into(),
        der_block_bytes: largest.into(),
        der_total_bytes: doc.decoded_len().into(),
        certificates: doc.block_count().into(),
    };
    drop(cert);
    let mut original = record_buffer(p.pem_limits)?;
    let input = tls_store::read_original(
        Path::new(&p.private_key),
        true,
        &mut original,
        p.pem_limits.max_encoded_bytes,
        context,
    )?;
    let doc = Document::parse(input, Role::PrivateKey, limits(p.pem_limits, 1))?;
    let block = doc.blocks().next().ok_or(Error::Invalid("key absent"))??;
    let footprint = certificates_footprint.merge(WebTlsPemFootprint {
        encoded_bytes: input.len().into(),
        der_block_bytes: block.decoded_len().into(),
        der_total_bytes: doc.decoded_len().into(),
        ..WebTlsPemFootprint::default()
    });
    let key = SecretDer::try_from(block)?;
    drop(original);
    let compiled = Bundle {
        chain,
        key,
        footprint,
    }
    .compile(p.work_limits)?;
    let current = now()?;
    if current < compiled.starts || current >= compiled.expires {
        return Err(Error::Invalid("provided identity time admission"));
    }
    Ok(compiled)
}

#[cfg(test)]
#[path = "../../../tests/unit/tls/crypto.rs"]
mod crypto_tests;
