// OPCUA for Rust
// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2017-2024 Adam Lock

//! Wrapper for X509 certificates, and related tooling.

use std::{
    self,
    collections::HashSet,
    fmt::{self, Debug, Formatter},
    net::{Ipv4Addr, Ipv6Addr, SocketAddr, ToSocketAddrs},
    result::Result,
};

use aws_lc_rs::digest::{self, SHA256};
use chrono::{DateTime, Utc};
use der::{Reader, Tagged};
type ChronoUtc = DateTime<Utc>;

use sha1::Digest;
use x509_cert::{
    self as x509,
    der::{asn1::Ia5String, Decode, Encode},
    ext::pkix::name::GeneralName,
};

use crate::rsa_key::{PrivateKey, PublicKey};
use opcua_types::admission::DecodeScope;
use x509::ext::pkix::name as xname;

use opcua_types::{status_code::StatusCode, ApplicationDescription, ByteString, Error};

use super::{hostname, thumbprint::Thumbprint};
use ng_gateway_pki::certificate::CertificateView;
use ng_gateway_pki::pem::{Document, Limits, Role};
use opcua_types::{admission::shared::SharedDecoded, EncodingResult};
use zeroize::Zeroizing;

mod generate;

/// Public certificate material is bounded before decode, allocation or retained publication.
pub(crate) const MAX_CERT_DER_BYTES: usize = 64 * 1024;
pub(crate) const MAX_CERT_ENCODED_BYTES: usize = 128 * 1024;

/// A validated certificate view borrows its caller's existing allocation and never creates an owner.
#[derive(Clone, Copy)]
pub struct CertificateRef<'a> {
    bytes: &'a [u8],
}

impl<'a> TryFrom<&'a [u8]> for CertificateRef<'a> {
    type Error = Error;
    fn try_from(bytes: &'a [u8]) -> Result<Self, Self::Error> {
        if bytes.is_empty() || bytes.len() > MAX_CERT_DER_BYTES {
            return Err(invalid_certificate());
        }
        CertificateView::parse(bytes).map_err(|_| invalid_certificate())?;
        Ok(Self { bytes })
    }
}

impl AsRef<[u8]> for CertificateRef<'_> {
    fn as_ref(&self) -> &[u8] {
        self.bytes
    }
}

fn invalid_certificate() -> Error {
    Error::new(
        StatusCode::BadCertificateInvalid,
        "Invalid or unsupported certificate material",
    )
}

const DEFAULT_KEYSIZE: u32 = 2048;
const DEFAULT_COUNTRY: &str = "IE";
const DEFAULT_STATE: &str = "Dublin";

#[derive(Debug, Default)]
/// Alternate names for an X509 certificate.
pub struct AlternateNames {
    /// List of alternative names.
    pub names: x509::ext::pkix::SubjectAltName,
}

impl AlternateNames {
    /// Create a new `AlternateNames` struct with no contents.
    pub fn new() -> Self {
        use x509::ext::pkix::SubjectAltName;
        Self {
            names: SubjectAltName(xname::GeneralNames::new()),
        }
    }

    /// Create a new list of alternate names from a list of addresses.
    pub fn new_from_addresses(ads: Vec<String>) -> Self {
        let mut result = Self::new();
        result.add_addresses(&ads);
        result
    }

    /// `true` if no alternate names are added.
    pub fn is_empty(&self) -> bool {
        self.names.0.is_empty()
    }

    /// Number of alternate names added.
    pub fn len(&self) -> usize {
        self.names.0.len()
    }

    /// Add an IPV4 address as alternate name.
    pub fn add_ipv4(&mut self, ad: &std::net::Ipv4Addr) {
        if let Ok(v) = x509::der::asn1::OctetString::new(ad.octets()) {
            self.names.0.push(xname::GeneralName::IpAddress(v));
        }
    }

    /// Add an IPV6 address as alternate name.
    pub fn add_ipv6(&mut self, ad: &std::net::Ipv6Addr) {
        if let Ok(v) = x509::der::asn1::OctetString::new(ad.octets()) {
            self.names.0.push(xname::GeneralName::IpAddress(v))
        }
    }

    /// Add a DNS name as alternate name.
    pub fn add_dns(&mut self, v: impl AsRef<str>) {
        if let Ok(v) = x509::der::asn1::Ia5String::new(v.as_ref()) {
            self.names.0.push(xname::GeneralName::DnsName(v));
        }
    }

    /// Add an IP or hostname.
    pub fn add_address(&mut self, v: impl AsRef<str>) {
        let v = v.as_ref();
        {
            if let Ok(ip) = v.parse::<std::net::Ipv4Addr>() {
                self.add_ipv4(&ip);
                return;
            }
        }
        {
            if let Ok(r) = v.parse::<std::net::Ipv6Addr>() {
                self.add_ipv6(&r);
                return;
            }
        }
        self.add_dns(v);
    }

    /// Add a URI.
    pub fn add_uri(&mut self, v: &str) {
        if let Ok(uri) = Ia5String::new(v) {
            self.names
                .0
                .push(xname::GeneralName::UniformResourceIdentifier(uri));
        }
    }

    /// Add a list of addresses.
    pub fn add_addresses(&mut self, ads: &[String]) {
        ads.iter().for_each(|h| {
            self.add_address(h);
        })
    }

    fn convert_name(name: &x509::ext::pkix::name::GeneralName) -> Option<String> {
        match name {
            GeneralName::DnsName(val) => Some(val.to_string()),
            GeneralName::DirectoryName(val) => Some(val.to_string()),
            GeneralName::Rfc822Name(val) => Some(val.to_string()),
            GeneralName::UniformResourceIdentifier(val) => Some(val.to_string()),
            GeneralName::IpAddress(val) => {
                let bytes = val.as_bytes();
                match bytes.len() {
                    4 => Some(Ipv4Addr::new(bytes[0], bytes[1], bytes[2], bytes[3]).to_string()),

                    16 => {
                        let a = ((bytes[0] as u16) << 8) | bytes[1] as u16;
                        let b = ((bytes[2] as u16) << 8) | bytes[3] as u16;
                        let c = ((bytes[4] as u16) << 8) | bytes[5] as u16;
                        let d = ((bytes[6] as u16) << 8) | bytes[7] as u16;
                        let e = ((bytes[8] as u16) << 8) | bytes[9] as u16;
                        let f = ((bytes[10] as u16) << 8) | bytes[11] as u16;
                        let g = ((bytes[12] as u16) << 8) | bytes[13] as u16;
                        let h = ((bytes[14] as u16) << 8) | bytes[15] as u16;
                        Some(Ipv6Addr::new(a, b, c, d, e, f, g, h).to_string())
                    }
                    _ => None,
                }
            }

            _ => None,
        }
    }

    /// Iterate over all the registered names.
    pub fn iter(&self) -> impl Iterator<Item = String> + '_ {
        AlternateNamesStringIterator {
            source: &self.names.0,
            index: 0,
        }
    }
}

struct AlternateNamesStringIterator<'a> {
    source: &'a xname::GeneralNames,
    index: usize,
}

impl Iterator for AlternateNamesStringIterator<'_> {
    type Item = String;

    fn next(&mut self) -> Option<Self::Item> {
        if self.index < self.source.len() {
            let converted = AlternateNames::convert_name(&self.source[self.index]);
            self.index += 1;

            match converted {
                None => Some("".to_string()),
                Some(val) => Some(val),
            }
        } else {
            None
        }
    }
}

impl From<Vec<String>> for AlternateNames {
    fn from(source: Vec<String>) -> Self {
        Self::new_from_addresses(source)
    }
}

/// Data for constructing an X509 certificate.
pub struct X509Data {
    /// Requested key size.
    pub key_size: u32,
    /// Certificate CN.
    pub common_name: String,
    /// Certificate organization.
    pub organization: String,
    /// Certificate organizational unit.
    pub organizational_unit: String,
    /// Certificate country.
    pub country: String,
    /// Certificate state.
    pub state: String,
    /// A list of alternate host names as text. The first entry is expected to be the application uri.
    /// The remainder are treated as IP addresses or DNS names depending on whether they parse as IPv4, IPv6 or neither.
    /// IP addresses are expected to be in their canonical form and you will run into trouble
    /// especially in IPv6 if they are not because string comparison may be used during validation.
    /// e.g. IPv6 canonical format shortens addresses by stripping leading zeros, sequences of zeros
    /// and using lowercase hex.
    pub alt_host_names: AlternateNames,
    /// The number of days the certificate is valid for, i.e. it will be valid from now until now + duration_days.
    pub certificate_duration_days: u32,
}

impl From<(ApplicationDescription, Option<Vec<String>>)> for X509Data {
    fn from(v: (ApplicationDescription, Option<Vec<String>>)) -> Self {
        let (application_description, addresses) = v;
        let application_uri = application_description.application_uri.as_ref();
        let mut alt_host_names = AlternateNames::new();
        Self::compute_alt_host_names(
            &mut alt_host_names,
            application_uri,
            addresses,
            true,
            true,
            true,
        );
        X509Data {
            key_size: DEFAULT_KEYSIZE,
            common_name: application_description.application_name.to_string(),
            organization: application_description.application_name.to_string(),
            organizational_unit: application_description.application_name.to_string(),
            country: DEFAULT_COUNTRY.to_string(),
            state: DEFAULT_STATE.to_string(),
            alt_host_names,
            certificate_duration_days: 365,
        }
    }
}

impl From<ApplicationDescription> for X509Data {
    fn from(v: ApplicationDescription) -> Self {
        X509Data::from((v, None))
    }
}

impl X509Data {
    /// Gets a list of possible dns hostnames for this device
    pub fn computer_hostnames() -> Vec<String> {
        let mut result = Vec::with_capacity(2);

        if let Ok(hostname) = hostname() {
            if !hostname.is_empty() {
                result.push(hostname);
            }
        }
        if result.is_empty() {
            // Look for environment vars
            if let Ok(machine_name) = std::env::var("COMPUTERNAME") {
                result.push(machine_name);
            }
            if let Ok(machine_name) = std::env::var("NAME") {
                result.push(machine_name);
            }
        }

        result
    }

    /// Create `AlternateNames` from the current host and application URI, with
    /// an optional extra list of addresses.
    pub fn alt_host_names(
        application_uri: &str,
        addresses: Option<Vec<String>>,
        add_localhost: bool,
        add_computer_name: bool,
        add_ip_addresses: bool,
    ) -> AlternateNames {
        let mut result = AlternateNames::new();
        Self::compute_alt_host_names(
            &mut result,
            application_uri,
            addresses,
            add_localhost,
            add_computer_name,
            add_ip_addresses,
        );
        result
    }

    /// Creates a list of uri + DNS hostnames using the supplied arguments
    fn compute_alt_host_names(
        result: &mut AlternateNames,
        application_uri: &str,
        addresses: Option<Vec<String>>,
        add_localhost: bool,
        add_computer_name: bool,
        add_ip_addresses: bool,
    ) {
        // The first name is the application uri

        result.add_uri(application_uri);

        // Addresses supplied by caller
        if let Some(addresses) = addresses {
            result.add_addresses(&addresses);
        }

        // The remainder are alternative IP/DNS entries
        if add_localhost {
            result.add_address("localhost");
            if add_ip_addresses {
                result.add_address("127.0.0.1");
                result.add_address("::1");
            }
        }
        // Get the machine name / ip address
        if add_computer_name {
            let computer_hostnames = Self::computer_hostnames();
            if add_ip_addresses {
                let mut ipaddresses = HashSet::new();
                // Iterate hostnames, produce a set of ip addresses from lookup, using set to eliminate duplicates
                computer_hostnames.iter().for_each(|h| {
                    ipaddresses.extend(Self::ipaddresses_from_hostname(h));
                });
                result.add_addresses(&computer_hostnames);
                ipaddresses.iter().for_each(|v| {
                    result.add_address(v);
                });
            } else {
                result.add_addresses(&computer_hostnames);
            }
        }
    }

    /// Do a hostname lookup, find matching IP addresses
    fn ipaddresses_from_hostname(hostname: &str) -> Vec<String> {
        // Get ip addresses
        if let Ok(addresses) = (hostname, 0u16).to_socket_addrs() {
            addresses
                .map(|addr| match addr {
                    SocketAddr::V4(addr) => addr.ip().to_string(),
                    SocketAddr::V6(addr) => addr.ip().to_string(),
                })
                .collect()
        } else {
            Vec::new()
        }
    }

    /// Creates a sample certificate for testing, sample purposes only
    pub fn sample_cert() -> X509Data {
        let mut alt_host_names = AlternateNames::new();
        Self::compute_alt_host_names(&mut alt_host_names, "urn:OPCUADemo", None, true, true, true);
        X509Data {
            key_size: 2048,
            common_name: "OPC UA Demo Key".to_string(),
            organization: "OPC UA for Rust".to_string(),
            organizational_unit: "OPC UA for Rust".to_string(),
            country: DEFAULT_COUNTRY.to_string(),
            state: DEFAULT_STATE.to_string(),
            alt_host_names,
            certificate_duration_days: 365,
        }
    }
}

#[derive(Debug)]
/// Error returned when handling X509 certificates.
pub struct X509Error;

impl fmt::Display for X509Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "X509Error")
    }
}

impl std::error::Error for X509Error {}

impl From<ng_gateway_pki::certificate::Error> for X509Error {
    fn from(_: ng_gateway_pki::certificate::Error) -> Self {
        Self
    }
}

impl From<x509::der::Error> for X509Error {
    fn from(_err: x509::der::Error) -> Self {
        X509Error
    }
}

#[derive(Clone)]
/// Wrapper around an X509 certificate.
pub struct X509 {
    material: SharedDecoded<Vec<u8>>,
}

impl Debug for X509 {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        // This impl will not write out the cert, and exists to keep derive happy
        // on structs that contain an X509 instance
        write!(f, "[x509]")
    }
}

impl X509 {
    /// Decode exactly one strict PEM certificate into its original admitted allocation.
    pub fn from_pem(data: &[u8], scope: DecodeScope) -> EncodingResult<Self> {
        let document = Document::parse(
            data,
            Role::Certificates,
            Limits {
                encoded_bytes: MAX_CERT_ENCODED_BYTES,
                decoded_block_bytes: MAX_CERT_DER_BYTES,
                decoded_total_bytes: MAX_CERT_DER_BYTES,
                blocks: 1,
            },
        )
        .map_err(|_| invalid_certificate())?;
        let block = document
            .blocks()
            .next()
            .ok_or_else(invalid_certificate)?
            .map_err(|_| invalid_certificate())?;
        let material = SharedDecoded::build(scope, |scope| {
            let mut bytes = Zeroizing::new(scope.vector::<u8>(block.decoded_len())?);
            bytes.resize(block.decoded_len(), 0);
            block
                .decode_into(&mut bytes)
                .map_err(|_| invalid_certificate())?;
            CertificateView::parse(&bytes).map_err(|_| invalid_certificate())?;
            Ok(std::mem::take(&mut *bytes))
        })?;
        Ok(Self { material })
    }

    /// Copy one complete DER certificate after admitting its backing in the original scope.
    pub fn from_der(data: &[u8], scope: DecodeScope) -> EncodingResult<Self> {
        if data.is_empty() || data.len() > MAX_CERT_DER_BYTES {
            return Err(invalid_certificate());
        }
        let material = SharedDecoded::build(scope, |scope| {
            CertificateView::parse(data).map_err(|_| invalid_certificate())?;
            let mut bytes = scope.vector::<u8>(data.len())?;
            bytes.extend_from_slice(data);
            Ok(bytes)
        })?;
        Ok(Self { material })
    }

    /// Borrow the exact original certificate bytes without serialization, cloning or new credit.
    pub fn as_der(&self) -> &[u8] {
        self.material.as_slice()
    }

    /// A clone retains this original domain and the same actual certificate allocation.
    pub fn allocation_budget(&self) -> &ng_gateway_runtime::admission::ByteBudget {
        self.material.allocation_budget()
    }

    /// Compare original allocation identity, including clones retained by another observer.
    pub fn is_admitted_by(&self, budget: &ng_gateway_runtime::admission::ByteBudget) -> bool {
        self.material.is_admitted_by(budget)
    }

    /// Return the RSA modulus width using a vetted borrowed key parser.
    pub fn public_key_size(&self) -> Result<usize, X509Error> {
        let view = CertificateView::parse(self.as_der())?;
        let encoded = view
            .public_key()
            .subject_public_key
            .as_bytes()
            .ok_or(X509Error)?;
        Ok(pkcs1::RsaPublicKey::from_der(encoded)?
            .modulus
            .as_bytes()
            .len())
    }

    /// Create an application certificate and key while retaining the original admission cause.
    pub fn cert_and_pkey(
        data: &X509Data,
        scope: DecodeScope,
    ) -> EncodingResult<(Self, PrivateKey)> {
        generate::validate_data(data)?;
        let key = PrivateKey::generate(data.key_size, scope)?;
        let certificate = Self::from_pkey(&key, data)?;
        Ok((certificate, key))
    }

    /// Self-sign borrowed identity fields with admitted DER work/output and the existing AWS-LC key.
    pub fn from_pkey(key: &PrivateKey, data: &X509Data) -> EncodingResult<Self> {
        let material = SharedDecoded::build(DecodeScope::new(key.allocation_budget()), |scope| {
            let bytes = generate::create(key, data, scope)?;
            CertificateView::parse(&bytes).map_err(|_| invalid_certificate())?;
            Ok(bytes)
        })?;
        Ok(Self { material })
    }

    /// Parse a nonempty wire certificate in the actual channel, request or session domain.
    pub fn from_byte_string(data: &ByteString, scope: DecodeScope) -> EncodingResult<Self> {
        match data.value.as_deref() {
            Some(bytes) if !bytes.is_empty() => Self::from_der(bytes, scope),
            _ => Err(invalid_certificate()),
        }
    }

    /// Import a public-only AWS-LC key while retaining the caller's original allocation domain.
    pub fn public_key(&self, scope: DecodeScope) -> Result<PublicKey, Error> {
        let temporary = scope.child()?;
        let view = CertificateView::parse(self.as_der()).map_err(|_| invalid_certificate())?;
        let info = view.public_key();
        let count: u32 = info
            .encoded_len()
            .map_err(|_| invalid_certificate())?
            .into();
        let mut encoded = temporary.vector::<u8>(count as usize)?;
        encoded.resize(count as usize, 0);
        info.encode_to_slice(&mut encoded)
            .map_err(|_| invalid_certificate())?;
        let encoded = temporary.finish(encoded);
        PublicKey::from_spki(&encoded, scope)
    }

    /// Compare the actual DER with a previously captured SHA-256 identity.
    pub fn matches_sha256(&self, expected: [u8; 32]) -> bool {
        digest::digest(&SHA256, self.as_der()).as_ref() == expected.as_slice()
    }

    /// Compare the exact borrowed RSA public material without allocating another native key.
    pub fn matches_private_key(&self, key: &PrivateKey) -> bool {
        CertificateView::parse(self.as_der()).is_ok_and(|view| {
            let info = view.public_key();
            info.algorithm.oid == const_oid::db::rfc5912::RSA_ENCRYPTION
                && info
                    .algorithm
                    .parameters
                    .is_none_or(|value| value.is_null())
                && info
                    .subject_public_key
                    .as_bytes()
                    .is_some_and(|public| public == key.public_key_der())
        })
    }

    /// Return the exact RSA bit length using borrowed canonical integers.
    pub fn key_length(&self) -> Result<usize, X509Error> {
        let view = CertificateView::parse(self.as_der())?;
        let key = pkcs1::RsaPublicKey::from_der(
            view.public_key()
                .subject_public_key
                .as_bytes()
                .ok_or(X509Error)?,
        )?;
        let modulus = key.modulus.as_bytes();
        let first = modulus.first().ok_or(X509Error)?;
        Ok(modulus.len() * 8 - first.leading_zeros() as usize)
    }

    /// Borrow the existing RFC4514 subject attribute display without an owned name tree.
    pub fn common_name(&self) -> Result<impl fmt::Display + '_, X509Error> {
        CertificateView::parse(self.as_der())?
            .subject()
            .attribute(const_oid::db::rfc4519::COMMON_NAME)
            .map_err(Into::into)
    }

    /// Validate the inclusive certificate validity interval without exposing peer material.
    pub fn validate_time(&self, now: &DateTime<Utc>) -> Result<(), Error> {
        let not_before = self.not_before().map_err(|_| {
            Error::new(
                StatusCode::BadCertificateInvalid,
                "Certificate start time is invalid",
            )
        })?;
        let not_after = self.not_after().map_err(|_| {
            Error::new(
                StatusCode::BadCertificateInvalid,
                "Certificate expiration time is invalid",
            )
        })?;
        if now < &not_before {
            return Err(Error::new(
                StatusCode::BadCertificateTimeInvalid,
                "Certificate is not yet valid",
            ));
        }
        if now > &not_after {
            return Err(Error::new(
                StatusCode::BadCertificateTimeInvalid,
                "Certificate has expired",
            ));
        }
        Ok(())
    }

    /// Validate typed DNS/IP SANs directly in the original DER; no SAN tree is copied.
    pub fn validate_hostname(&self, hostname: &str) -> Result<(), Error> {
        let valid_input = rustls_pki_types::ServerName::try_from(hostname).is_ok();
        let matches = self
            .match_san(|name| match name.tag() {
                der::Tag::ContextSpecific {
                    number: der::TagNumber::N2,
                    constructed: false,
                } => std::str::from_utf8(name.value())
                    .is_ok_and(|value| value.eq_ignore_ascii_case(hostname)),
                der::Tag::ContextSpecific {
                    number: der::TagNumber::N7,
                    constructed: false,
                } => hostname
                    .parse::<std::net::IpAddr>()
                    .is_ok_and(|ip| match ip {
                        std::net::IpAddr::V4(ip) => name.value() == ip.octets(),
                        std::net::IpAddr::V6(ip) => name.value() == ip.octets(),
                    }),
                _ => false,
            })
            .map_err(|_| invalid_certificate())?;
        if valid_input && matches {
            Ok(())
        } else {
            Err(Error::new(
                StatusCode::BadCertificateHostNameInvalid,
                "Certificate hostname validation failed",
            ))
        }
    }

    /// Match an exact URI SAN without positional assumptions or allocated name arrays.
    pub fn validate_application_uri(&self, application_uri: &str) -> Result<(), Error> {
        let matches = self
            .match_san(|name| {
                name.tag()
                    == der::Tag::ContextSpecific {
                        number: der::TagNumber::N6,
                        constructed: false,
                    }
                    && name.value() == application_uri.as_bytes()
            })
            .map_err(|_| invalid_certificate())?;
        if !application_uri.is_empty() && matches {
            Ok(())
        } else {
            Err(Error::new(
                StatusCode::BadCertificateUriInvalid,
                "Certificate application URI validation failed",
            ))
        }
    }

    fn match_san(
        &self,
        mut predicate: impl FnMut(der::asn1::AnyRef<'_>) -> bool,
    ) -> Result<bool, X509Error> {
        let view = CertificateView::parse(self.as_der())?;
        let Some(value) = view.extension(const_oid::db::rfc5280::ID_CE_SUBJECT_ALT_NAME)? else {
            return Ok(false);
        };
        let sequence = der::asn1::AnyRef::from_der(value)?;
        if sequence.tag() != der::Tag::Sequence {
            return Err(X509Error);
        }
        let mut reader = der::SliceReader::new(sequence.value())?;
        let mut matches = false;
        while !reader.is_finished() {
            matches |= predicate(der::asn1::AnyRef::decode(&mut reader)?);
        }
        Ok(matches)
    }

    /// OPC UA Part 6 MessageChunk structure
    ///
    /// The thumbprint is the SHA1 digest of the DER form of the certificate. The hash is 160 bits
    /// (20 bytes) in length and is sent in some secure conversation headers.
    ///
    /// The thumbprint might be used by the server / client for look-up purposes.
    pub fn thumbprint(&self) -> Result<Thumbprint, X509Error> {
        Ok(Thumbprint::new(&sha1::Sha1::digest(self.as_der())))
    }

    /// Borrow the validity start without constructing an owned certificate representation.
    pub fn not_before(&self) -> Result<ChronoUtc, X509Error> {
        let seconds = CertificateView::parse(self.as_der())?
            .validity()?
            .not_before
            .timestamp();
        ChronoUtc::from_timestamp(seconds, 0).ok_or(X509Error)
    }

    /// Borrow the validity end, preserving signed historical epoch facts.
    pub fn not_after(&self) -> Result<ChronoUtc, X509Error> {
        let seconds = CertificateView::parse(self.as_der())?
            .validity()?
            .not_after
            .timestamp();
        ChronoUtc::from_timestamp(seconds, 0).ok_or(X509Error)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ng_gateway_runtime::admission::ByteBudget;
    use std::fs;

    /// Public identity validation precedes key admission, and later encoding keeps typed quota errors.
    #[test]
    fn borrowed_generation_preflight_quota_and_final_owner_recovery(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut data = X509Data {
            key_size: 2048,
            common_name: "Quota owner".into(),
            organization: "ng-gateway".into(),
            organizational_unit: "generation".into(),
            country: "invalid-country".into(),
            state: "Dublin".into(),
            alt_host_names: X509Data::alt_host_names("urn:ng:borrowed", None, true, false, true),
            certificate_duration_days: 1,
        };
        let empty = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(0).expect("test quota total"))
                .expect("test budget admission")
        };
        let error = X509::cert_and_pkey(&data, DecodeScope::new(&empty))
            .expect_err("invalid identity must be refused before key factory admission");
        assert_eq!(error.status(), StatusCode::BadCertificateInvalid);
        assert_eq!(
            empty.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        data.country = "IE".into();
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(1024 * 1024).expect("test quota total"))
                .expect("test budget admission")
        };
        let key = PrivateKey::generate(data.key_size, DecodeScope::new(&budget))?;
        let baseline = budget.used_bytes();
        let full = budget
            .reserve(budget.limit() - baseline)
            .ok_or("exhaust original generation domain")?;
        let error = X509::from_pkey(&key, &data)
            .expect_err("full generation domain must not erase its admission cause");
        assert_eq!(error.status(), StatusCode::BadEncodingLimitsExceeded);
        drop(full);
        assert_eq!(budget.used_bytes(), baseline);
        let cert = X509::from_pkey(&key, &data)?;
        assert!(cert.is_admitted_by(&budget));
        cert.validate_application_uri("urn:ng:borrowed")?;
        let original_der = cert.as_der().to_vec();
        let observer = cert.clone();
        drop(cert);
        assert_eq!(observer.as_der(), original_der);
        drop(observer);
        assert_eq!(budget.used_bytes(), baseline);
        drop(key);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }

    /// Clones share actual certificate backing and retain its credit through the last observer.
    #[test]
    fn original_certificate_domain_refuses_full_credit_and_retires_after_last_clone(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let (fixture, _) = crate::tests::make_test_cert_2048();
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(256 * 1024).expect("test quota total"))
                .expect("test budget admission")
        };
        let certificate = X509::from_der(fixture.as_der(), DecodeScope::new(&budget))?;
        assert!(certificate.is_admitted_by(&budget));
        let charged = budget.used_bytes();
        assert!(charged > certificate.as_der().len());
        let observer = certificate.clone();
        assert_eq!(certificate.as_der().as_ptr(), observer.as_der().as_ptr());
        assert_eq!(budget.used_bytes(), charged);
        let full = budget
            .reserve(budget.limit() - charged)
            .ok_or("fill original certificate domain")?;
        let error = X509::from_der(fixture.as_der(), DecodeScope::new(&budget))
            .expect_err("full original domain must refuse another certificate before copying");
        assert_eq!(error.status(), StatusCode::BadEncodingLimitsExceeded);
        drop(full);
        drop(certificate);
        assert_eq!(budget.used_bytes(), charged);
        assert_eq!(observer.as_der(), fixture.as_der());
        drop(observer);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        let recovered = X509::from_der(fixture.as_der(), DecodeScope::new(&budget))?;
        assert!(recovered.is_admitted_by(&budget));
        drop(recovered);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }

    /// The actual store file path uses its original domain for both read and retained parse.
    #[test]
    fn original_store_read_denies_exhaustion_recovers_and_keeps_last_certificate_credit(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let (fixture, _) = crate::tests::make_test_cert_2048();
        let root = tempfile::tempdir()?;
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(256 * 1024).expect("test quota total"))
                .expect("test budget admission")
        };
        let store = crate::CertificateStore::new(root.path(), budget.clone());
        store.ensure_pki_path()?;
        let path = store.own_certificate_path();
        fs::create_dir_all(path.parent().ok_or("certificate parent")?)?;
        fs::write(&path, fixture.as_der())?;
        let full = budget
            .reserve(budget.limit() - budget.used_bytes())
            .ok_or("fill original store domain")?;
        assert!(
            store.read_own_cert().is_err(),
            "original store must refuse before allocating its read buffer"
        );
        assert_eq!(budget.used_bytes(), budget.limit());
        drop(full);
        let certificate = store.read_own_cert()?;
        assert!(certificate.is_admitted_by(&budget));
        let charged = budget.used_bytes();
        assert!(charged > certificate.as_der().len());
        let observer = certificate.clone();
        drop(certificate);
        drop(store);
        assert_eq!(budget.used_bytes(), charged);
        assert_eq!(observer.as_der(), fixture.as_der());
        drop(observer);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        assert_eq!(
            fs::read(path)?,
            fixture.as_der(),
            "refusal cannot mutate the committed identity"
        );
        Ok(())
    }

    #[test]
    fn certificate_der_plan_key_width_and_streamed_digest_match_actual_encoding(
    ) -> Result<(), Box<dyn std::error::Error>> {
        for key_size in [2048, 4096] {
            let data = X509Data {
                key_size,
                common_name: "DER admission fixture".into(),
                organization: "ng-gateway".into(),
                organizational_unit: "tests".into(),
                country: "IE".into(),
                state: "Dublin".into(),
                alt_host_names: AlternateNames::new(),
                certificate_duration_days: 1,
            };
            let (certificate, private_key) =
                X509::cert_and_pkey(&data, crate::tests::fixture_scope())?;
            let der = certificate.as_der().to_vec();
            assert_eq!(certificate.as_der().len(), der.len());
            assert_eq!(certificate.public_key_size()?, private_key.size());
            let view = CertificateView::parse(certificate.as_der())?;
            let usage = x509::ext::pkix::KeyUsage::from_der(
                view.extension(const_oid::db::rfc5280::ID_CE_KEY_USAGE)?
                    .ok_or("generated certificate KU")?,
            )?;
            assert!(
                !usage.key_cert_sign(),
                "non-CA application identity cannot sign certificates"
            );
            assert_eq!(
                certificate.public_key_size()?,
                certificate
                    .public_key(crate::tests::fixture_scope())?
                    .size()
            );
            assert_eq!(
                certificate.thumbprint()?.value(),
                sha1::Sha1::digest(&der).as_slice()
            );
            let reparsed = X509::from_der(&der, crate::tests::fixture_scope())?;
            assert_eq!(reparsed.as_der().to_vec(), der);
            assert_eq!(reparsed.thumbprint()?, certificate.thumbprint()?);
        }
        Ok(())
    }

    /*
        #[test]
        fn parse_asn1_date_test() {
            use chrono::{Datelike, Timelike};

            assert!(X509::parse_asn1_date("").is_err());
            assert!(X509::parse_asn1_date("Jan 69 00:00:00 1970").is_err());
            assert!(X509::parse_asn1_date("Feb 21 00:00:00 1970").is_ok());
            assert!(X509::parse_asn1_date("Feb 21 00:00:00 1970 GMT").is_ok());

            let dt: DateTime<Utc> = X509::parse_asn1_date("Feb 21 12:45:30 1999 GMT").unwrap();
            assert_eq!(dt.month(), 2);
            assert_eq!(dt.day(), 21);
            assert_eq!(dt.hour(), 12);
            assert_eq!(dt.minute(), 45);
            assert_eq!(dt.second(), 30);
            assert_eq!(dt.year(), 1999);
        }
    */

    /// This test checks that a cert will validate dns or ip entries in the subject alt host names
    #[test]
    fn alt_hostnames() {
        let mut alt_host_names = AlternateNames::new();
        alt_host_names.add_dns("uri:foo"); //the application uri
        alt_host_names.add_address("host2");
        alt_host_names.add_address("www.google.com");
        alt_host_names.add_address("192.168.1.1");
        alt_host_names.add_address("::1");

        // Create a cert with alt hostnames which are both IP and DNS entries
        let args = X509Data {
            key_size: 2048,
            common_name: "x".to_string(),
            organization: "x.org".to_string(),
            organizational_unit: "x.org ops".to_string(),
            country: "EN".to_string(),
            state: "London".to_string(),
            alt_host_names,
            certificate_duration_days: 60,
        };

        let (x509, _pkey) = X509::cert_and_pkey(&args, crate::tests::fixture_scope()).unwrap();

        assert!(x509.validate_hostname("").is_err());
        assert!(x509.validate_hostname("uri:foo").is_err()); // The application uri should not be valid
        assert!(x509.validate_hostname("192.168.1.0").is_err());
        assert!(x509.validate_hostname("www.cnn.com").is_err());
        assert!(x509.validate_hostname("host1").is_err());

        args.alt_host_names.iter().skip(1).for_each(|n| {
            assert!(x509.validate_hostname(n.as_str()).is_ok());
        })
    }
}
