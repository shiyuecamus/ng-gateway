//! Borrowed certificate encoding with original-domain work and output admission.

use crate::{
    rsa_key::{PrivateKey, RsaSignatureAlgorithm},
    X509Data,
};
use der::{
    asn1::{AnyRef, BitStringRef, ContextSpecificRef, ObjectIdentifier, OctetStringRef, UintRef},
    Decode, Encode, EncodeValue, Length, Sequence, Tag, TagMode, TagNumber, Tagged, Writer,
};
use opcua_types::{admission::DecodeScope, EncodingResult, Error, StatusCode};
use sha1::Digest as _;
use x509_cert::{
    certificate::Version,
    spki::{AlgorithmIdentifierRef, SubjectPublicKeyInfoRef},
    time::Validity,
};

use aws_lc_rs::rand::{SecureRandom, SystemRandom};
use std::time::Duration;

const MAX_DER: usize = super::MAX_CERT_DER_BYTES;

/// Reject invalid public identity input before expensive key generation or borrowed rendering.
pub(super) fn validate_data(data: &X509Data) -> EncodingResult<()> {
    if data.certificate_duration_days == 0 {
        return Err(invalid());
    }
    let subject: u32 = Subject::new(data)?
        .encoded_len()
        .map_err(|_| invalid())?
        .into();
    let san: u32 = data
        .alt_host_names
        .names
        .encoded_len()
        .map_err(|_| invalid())?
        .into();
    if (subject as usize)
        .checked_mul(2)
        .and_then(|size| size.checked_add(san as usize))
        .is_none_or(|size| size > MAX_DER)
    {
        return Err(Error::new(
            StatusCode::BadEncodingLimitsExceeded,
            "Certificate identity exceeds DER bounds",
        ));
    }
    Ok(())
}

/// Native signing starts only after every DER and signature/output buffer has been admitted.
pub(super) fn create(
    key: &PrivateKey,
    data: &X509Data,
    scope: &DecodeScope,
) -> EncodingResult<Vec<u8>> {
    validate_data(data)?;
    let validity = Validity::from_now(Duration::from_secs(
        u64::from(data.certificate_duration_days) * 86400,
    ))
    .map_err(|_| invalid())?;
    let mut serial = [0u8; 20];
    SystemRandom::new()
        .fill(&mut serial)
        .map_err(|_| invalid())?;
    serial[0] &= 0x7f;
    encode_with_identity(key, key.public_key_der(), data, validity, &serial, scope)
}

fn invalid() -> Error {
    Error::new(
        StatusCode::BadCertificateInvalid,
        "Invalid application certificate identity",
    )
}

/// Every encoded buffer is admitted before allocation, including work and final output.
fn encode(value: &impl Encode, scope: &DecodeScope) -> EncodingResult<Vec<u8>> {
    let length: u32 = value.encoded_len().map_err(|_| invalid())?.into();
    if length as usize > MAX_DER {
        return Err(invalid());
    }
    let mut bytes = scope.vector::<u8>(length as usize)?;
    bytes.resize(length as usize, 0);
    let result = value.encode_to_slice(&mut bytes).map_err(|_| invalid())?;
    if result.len() != length as usize {
        return Err(invalid());
    }
    Ok(bytes)
}

#[derive(Clone, Copy, Sequence)]
struct Attribute<'a> {
    oid: ObjectIdentifier,
    value: AnyRef<'a>,
}

struct Rdn<'a>(&'a Attribute<'a>);

impl Tagged for Rdn<'_> {
    fn tag(&self) -> Tag {
        Tag::Set
    }
}
impl EncodeValue for Rdn<'_> {
    fn value_len(&self) -> der::Result<Length> {
        self.0.encoded_len()
    }
    fn encode_value(&self, writer: &mut impl Writer) -> der::Result<()> {
        self.0.encode(writer)
    }
}

struct Subject<'a> {
    attributes: [Option<Attribute<'a>>; 5],
}

impl<'a> Subject<'a> {
    fn new(data: &'a X509Data) -> EncodingResult<Self> {
        let mut attributes = [None; 5];
        let inputs = [
            (
                const_oid::db::rfc2256::STATE_OR_PROVINCE_NAME,
                data.state.as_str(),
                Tag::Utf8String,
            ),
            (
                const_oid::db::rfc4519::COUNTRY_NAME,
                data.country.as_str(),
                Tag::PrintableString,
            ),
            (
                const_oid::db::rfc4519::ORGANIZATIONAL_UNIT_NAME,
                data.organizational_unit.as_str(),
                Tag::Utf8String,
            ),
            (
                const_oid::db::rfc4519::ORGANIZATION_NAME,
                data.organization.as_str(),
                Tag::Utf8String,
            ),
            (
                const_oid::db::rfc4519::COMMON_NAME,
                data.common_name.as_str(),
                Tag::Utf8String,
            ),
        ];
        for (target, (oid, value, tag)) in attributes.iter_mut().zip(inputs) {
            if value.is_empty() {
                continue;
            }
            if tag == Tag::PrintableString {
                if value.len() != 2 {
                    return Err(invalid());
                }
                der::asn1::PrintableStringRef::new(value).map_err(|_| invalid())?;
            }
            *target = Some(Attribute {
                oid,
                value: AnyRef::new(tag, value.as_bytes()).map_err(|_| invalid())?,
            });
        }
        if attributes.iter().all(Option::is_none) {
            return Err(invalid());
        }
        Ok(Self { attributes })
    }
}

impl Tagged for Subject<'_> {
    fn tag(&self) -> Tag {
        Tag::Sequence
    }
}
impl EncodeValue for Subject<'_> {
    fn value_len(&self) -> der::Result<Length> {
        self.attributes
            .iter()
            .flatten()
            .try_fold(Length::ZERO, |length, attribute| {
                length + Rdn(attribute).encoded_len()?
            })
    }
    fn encode_value(&self, writer: &mut impl Writer) -> der::Result<()> {
        for attribute in self.attributes.iter().flatten() {
            Rdn(attribute).encode(writer)?;
        }
        Ok(())
    }
}

struct IssuerNames<'a>(&'a AnyRef<'a>);
impl Tagged for IssuerNames<'_> {
    fn tag(&self) -> Tag {
        Tag::Sequence
    }
}
impl EncodeValue for IssuerNames<'_> {
    fn value_len(&self) -> der::Result<Length> {
        ContextSpecificRef {
            tag_number: TagNumber::N4,
            tag_mode: TagMode::Explicit,
            value: self.0,
        }
        .encoded_len()
    }
    fn encode_value(&self, writer: &mut impl Writer) -> der::Result<()> {
        ContextSpecificRef {
            tag_number: TagNumber::N4,
            tag_mode: TagMode::Explicit,
            value: self.0,
        }
        .encode(writer)
    }
}

struct Authority<'a> {
    key: OctetStringRef<'a>,
    issuer: AnyRef<'a>,
    serial: UintRef<'a>,
}
impl Tagged for Authority<'_> {
    fn tag(&self) -> Tag {
        Tag::Sequence
    }
}
impl EncodeValue for Authority<'_> {
    fn value_len(&self) -> der::Result<Length> {
        let a = ContextSpecificRef {
            tag_number: TagNumber::N0,
            tag_mode: TagMode::Implicit,
            value: &self.key,
        }
        .encoded_len()?;
        let b = ContextSpecificRef {
            tag_number: TagNumber::N1,
            tag_mode: TagMode::Implicit,
            value: &self.issuer,
        }
        .encoded_len()?;
        let c = ContextSpecificRef {
            tag_number: TagNumber::N2,
            tag_mode: TagMode::Implicit,
            value: &self.serial,
        }
        .encoded_len()?;
        a + b + c
    }
    fn encode_value(&self, writer: &mut impl Writer) -> der::Result<()> {
        ContextSpecificRef {
            tag_number: TagNumber::N0,
            tag_mode: TagMode::Implicit,
            value: &self.key,
        }
        .encode(writer)?;
        ContextSpecificRef {
            tag_number: TagNumber::N1,
            tag_mode: TagMode::Implicit,
            value: &self.issuer,
        }
        .encode(writer)?;
        ContextSpecificRef {
            tag_number: TagNumber::N2,
            tag_mode: TagMode::Implicit,
            value: &self.serial,
        }
        .encode(writer)
    }
}

struct Purposes([ObjectIdentifier; 2]);
impl Tagged for Purposes {
    fn tag(&self) -> Tag {
        Tag::Sequence
    }
}
impl EncodeValue for Purposes {
    fn value_len(&self) -> der::Result<Length> {
        self.0[0].encoded_len()? + self.0[1].encoded_len()?
    }
    fn encode_value(&self, writer: &mut impl Writer) -> der::Result<()> {
        self.0[0].encode(writer)?;
        self.0[1].encode(writer)
    }
}

#[derive(Clone, Copy, Sequence)]
struct Extension<'a> {
    oid: ObjectIdentifier,
    #[asn1(default = "Default::default")]
    critical: bool,
    value: OctetStringRef<'a>,
}

struct Extensions<'a>(&'a [Extension<'a>]);
impl Tagged for Extensions<'_> {
    fn tag(&self) -> Tag {
        Tag::Sequence
    }
}
impl EncodeValue for Extensions<'_> {
    fn value_len(&self) -> der::Result<Length> {
        self.0.iter().try_fold(Length::ZERO, |length, extension| {
            length + extension.encoded_len()?
        })
    }
    fn encode_value(&self, writer: &mut impl Writer) -> der::Result<()> {
        for extension in self.0 {
            extension.encode(writer)?;
        }
        Ok(())
    }
}

#[derive(Sequence)]
struct Tbs<'a> {
    #[asn1(context_specific = "0", default = "Default::default")]
    version: Version,
    serial: UintRef<'a>,
    signature: AlgorithmIdentifierRef<'a>,
    issuer: AnyRef<'a>,
    validity: Validity,
    subject: AnyRef<'a>,
    public_key: SubjectPublicKeyInfoRef<'a>,
    #[asn1(context_specific = "3", tag_mode = "EXPLICIT", optional = "true")]
    extensions: Option<AnyRef<'a>>,
}

#[derive(Sequence)]
struct Certificate<'a> {
    tbs: AnyRef<'a>,
    algorithm: AlgorithmIdentifierRef<'a>,
    signature: BitStringRef<'a>,
}

/// Render one exact public identity using borrowed DER components and vetted primitives.
fn encode_with_identity(
    key: &PrivateKey,
    public_key_der: &[u8],
    data: &X509Data,
    validity: Validity,
    serial_bytes: &[u8],
    scope: &DecodeScope,
) -> EncodingResult<Vec<u8>> {
    let temporary = scope.child()?;
    if serial_bytes.is_empty()
        || serial_bytes.len() > 20
        || serial_bytes.iter().all(|byte| *byte == 0)
    {
        return Err(invalid());
    }
    let subject = encode(&Subject::new(data)?, &temporary)?;
    let subject = AnyRef::from_der(&subject).map_err(|_| invalid())?;
    let serial = UintRef::new(serial_bytes).map_err(|_| invalid())?;
    let algorithm = AlgorithmIdentifierRef {
        oid: const_oid::db::rfc5912::SHA_256_WITH_RSA_ENCRYPTION,
        parameters: Some(AnyRef::NULL),
    };
    let public_key = SubjectPublicKeyInfoRef {
        algorithm: AlgorithmIdentifierRef {
            oid: const_oid::db::rfc5912::RSA_ENCRYPTION,
            parameters: Some(AnyRef::NULL),
        },
        subject_public_key: BitStringRef::from_bytes(public_key_der).map_err(|_| invalid())?,
    };
    let ski = sha1::Sha1::digest(public_key_der);
    let ski_value = encode(
        &OctetStringRef::new(&ski).map_err(|_| invalid())?,
        &temporary,
    )?;
    let issuer_names = encode(&IssuerNames(&subject), &temporary)?;
    let aki_value = encode(
        &Authority {
            key: OctetStringRef::new(&ski).map_err(|_| invalid())?,
            issuer: AnyRef::from_der(&issuer_names).map_err(|_| invalid())?,
            serial,
        },
        &temporary,
    )?;
    let constraints = encode(
        &x509_cert::ext::pkix::BasicConstraints {
            ca: false,
            path_len_constraint: None,
        },
        &temporary,
    )?;
    let usage = x509_cert::ext::pkix::KeyUsage(
        x509_cert::ext::pkix::KeyUsages::DigitalSignature
            | x509_cert::ext::pkix::KeyUsages::NonRepudiation
            | x509_cert::ext::pkix::KeyUsages::KeyEncipherment
            | x509_cert::ext::pkix::KeyUsages::DataEncipherment,
    );
    let usage = encode(&usage, &temporary)?;
    let purposes = encode(
        &Purposes([
            const_oid::db::rfc5280::ID_KP_CLIENT_AUTH,
            const_oid::db::rfc5280::ID_KP_SERVER_AUTH,
        ]),
        &temporary,
    )?;
    let san = encode(&data.alt_host_names.names, &temporary)?;
    let extension = |oid, critical, bytes| -> EncodingResult<Extension<'_>> {
        Ok(Extension {
            oid,
            critical,
            value: OctetStringRef::new(bytes).map_err(|_| invalid())?,
        })
    };
    let extensions = [
        extension(
            const_oid::db::rfc5280::ID_CE_SUBJECT_KEY_IDENTIFIER,
            false,
            ski_value.as_slice(),
        )?,
        extension(
            const_oid::db::rfc5280::ID_CE_AUTHORITY_KEY_IDENTIFIER,
            false,
            aki_value.as_slice(),
        )?,
        extension(
            const_oid::db::rfc5280::ID_CE_BASIC_CONSTRAINTS,
            true,
            constraints.as_slice(),
        )?,
        extension(
            const_oid::db::rfc5280::ID_CE_KEY_USAGE,
            true,
            usage.as_slice(),
        )?,
        extension(
            const_oid::db::rfc5280::ID_CE_EXT_KEY_USAGE,
            true,
            purposes.as_slice(),
        )?,
        extension(
            const_oid::db::rfc5280::ID_CE_SUBJECT_ALT_NAME,
            false,
            san.as_slice(),
        )?,
    ];
    let extensions = encode(
        &Extensions(&extensions[..if data.alt_host_names.is_empty() { 5 } else { 6 }]),
        &temporary,
    )?;
    let tbs = Tbs {
        version: Version::V3,
        serial,
        signature: algorithm,
        issuer: subject,
        validity,
        subject,
        public_key,
        extensions: Some(AnyRef::from_der(&extensions).map_err(|_| invalid())?),
    };
    let tbs = encode(&tbs, &temporary)?;
    let mut signature = temporary.vector::<u8>(key.size())?;
    signature.resize(key.size(), 0);
    let placeholder = Certificate {
        tbs: AnyRef::from_der(&tbs).map_err(|_| invalid())?,
        algorithm,
        signature: BitStringRef::from_bytes(&signature).map_err(|_| invalid())?,
    };
    let length: u32 = placeholder.encoded_len().map_err(|_| invalid())?.into();
    if length as usize > MAX_DER {
        return Err(invalid());
    }
    // Final output admission precedes native signing, including first-use key cache effects.
    let mut result = scope.vector::<u8>(length as usize)?;
    result.resize(length as usize, 0);
    let signed = key.sign(RsaSignatureAlgorithm::Pkcs1Sha256, &tbs, &mut signature)?;
    if signed != key.size() {
        return Err(invalid());
    }
    let certificate = Certificate {
        tbs: AnyRef::from_der(&tbs).map_err(|_| invalid())?,
        algorithm,
        signature: BitStringRef::from_bytes(&signature).map_err(|_| invalid())?,
    };
    if certificate
        .encode_to_slice(&mut result)
        .map_err(|_| invalid())?
        .len()
        != length as usize
    {
        return Err(invalid());
    }
    Ok(result)
}
