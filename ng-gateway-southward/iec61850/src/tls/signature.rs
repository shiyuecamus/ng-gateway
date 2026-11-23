//! One strong signature policy for every certificate and authenticated complete CRL.

use crate::config::config_error;
use der_parser::{
    asn1_rs::{Any, Class, FromDer, Oid, Tag},
    der::parse_der,
};
use ng_gateway_sdk::error::DriverResult;
use x509_parser::{
    oid_registry::{
        OID_EC_P256, OID_KEY_TYPE_EC_PUBLIC_KEY, OID_NIST_EC_P384, OID_NIST_HASH_SHA256,
        OID_NIST_HASH_SHA384, OID_NIST_HASH_SHA512, OID_PKCS1_RSAENCRYPTION, OID_PKCS1_RSASSAPSS,
        OID_PKCS1_SHA256WITHRSA, OID_PKCS1_SHA384WITHRSA, OID_PKCS1_SHA512WITHRSA,
        OID_SIG_ECDSA_WITH_SHA256, OID_SIG_ECDSA_WITH_SHA384, OID_SIG_ED25519,
    },
    public_key::RSAPublicKey,
    signature_algorithm::RsaSsaPssParams,
    x509::{AlgorithmIdentifier, SubjectPublicKeyInfo},
};

/// Require identical signed/outer declarations and exactly supported secure parameters.
/// Primitive verification stays in the vetted crypto provider, never in this adapter.
pub(super) fn validate(
    inner: &AlgorithmIdentifier<'_>,
    outer: &AlgorithmIdentifier<'_>,
) -> DriverResult<()> {
    if inner != outer {
        return Err(config_error(
            "material signature algorithm declarations differ",
        ));
    }
    let algorithm = &outer.algorithm;
    if *algorithm == OID_PKCS1_SHA256WITHRSA
        || *algorithm == OID_PKCS1_SHA384WITHRSA
        || *algorithm == OID_PKCS1_SHA512WITHRSA
    {
        if outer.parameters.as_ref().is_none_or(|value| !null(value)) {
            return Err(config_error(
                "RSA signature requires canonical NULL parameters",
            ));
        }
    } else if *algorithm == OID_SIG_ECDSA_WITH_SHA256
        || *algorithm == OID_SIG_ECDSA_WITH_SHA384
        || *algorithm == OID_SIG_ED25519
    {
        if outer.parameters.is_some() {
            return Err(config_error(
                "ECDSA/Ed25519 signature parameters must be absent",
            ));
        }
    } else if *algorithm == OID_PKCS1_RSASSAPSS {
        pss(outer
            .parameters
            .as_ref()
            .ok_or_else(|| config_error("RSA-PSS parameters are absent"))?)?;
    } else {
        return Err(config_error(
            "unsupported or weak material signature algorithm",
        ));
    }
    Ok(())
}

/// Bound supported public key declarations before a convenience primitive uses raw bits.
/// RSA-PSS-restricted SPKI is explicitly unsupported; it cannot silently become generic RSA.
pub(super) fn validate_key(key: &SubjectPublicKeyInfo<'_>) -> DriverResult<()> {
    if key.subject_public_key.unused_bits != 0 {
        return Err(config_error("material public key has nonzero unused bits"));
    }
    let algorithm = &key.algorithm.algorithm;
    if *algorithm == OID_PKCS1_RSAENCRYPTION {
        if key
            .algorithm
            .parameters
            .as_ref()
            .is_none_or(|value| !null(value))
        {
            return Err(config_error(
                "RSA public key requires canonical NULL parameters",
            ));
        }
        let (remaining, rsa) = RSAPublicKey::from_der(key.subject_public_key.data.as_ref())
            .map_err(|_| config_error("RSA public key DER is invalid"))?;
        if !remaining.is_empty() || !(2048..=8192).contains(&rsa.key_size()) {
            return Err(config_error(
                "RSA public key must preserve one 2048..=8192 bit modulus",
            ));
        }
    } else if *algorithm == OID_KEY_TYPE_EC_PUBLIC_KEY {
        let curve = key
            .algorithm
            .parameters
            .as_ref()
            .and_then(|value| value.as_oid().ok())
            .ok_or_else(|| config_error("EC public key requires a named curve"))?;
        let bytes = if curve == OID_EC_P256 {
            65
        } else if curve == OID_NIST_EC_P384 {
            97
        } else {
            return Err(config_error("EC public key curve is unsupported"));
        };
        if key.subject_public_key.data.len() != bytes
            || key.subject_public_key.data.first() != Some(&4)
        {
            return Err(config_error(
                "EC public key must be an uncompressed supported point",
            ));
        }
    } else if *algorithm == OID_SIG_ED25519 {
        if key.algorithm.parameters.is_some() || key.subject_public_key.data.len() != 32 {
            return Err(config_error(
                "Ed25519 public key parameters or width are invalid",
            ));
        }
    } else {
        return Err(config_error("material public key algorithm is unsupported"));
    }
    Ok(())
}

/// Bind the declared signature family to its actual issuer's declared key family.
pub(super) fn matches_key(
    signature: &AlgorithmIdentifier<'_>,
    key: &SubjectPublicKeyInfo<'_>,
) -> DriverResult<bool> {
    validate_key(key)?;
    let signature = &signature.algorithm;
    let key = &key.algorithm.algorithm;
    Ok(
        if *signature == OID_PKCS1_SHA256WITHRSA
            || *signature == OID_PKCS1_SHA384WITHRSA
            || *signature == OID_PKCS1_SHA512WITHRSA
            || *signature == OID_PKCS1_RSASSAPSS
        {
            *key == OID_PKCS1_RSAENCRYPTION
        } else if *signature == OID_SIG_ECDSA_WITH_SHA256 || *signature == OID_SIG_ECDSA_WITH_SHA384
        {
            *key == OID_KEY_TYPE_EC_PUBLIC_KEY
        } else {
            *signature == OID_SIG_ED25519 && *key == OID_SIG_ED25519
        },
    )
}

/// ASN.1 NULL must be primitive, universal and empty.
fn null(value: &Any<'_>) -> bool {
    value.header.class() == Class::Universal
        && value.tag() == Tag::Null
        && !value.header.is_constructed()
        && value.data.is_empty()
}

/// Ring's PSS primitives bind the digest, MGF1 digest, digest-sized salt and trailer 1.
/// Reject declarations the underlying convenience verifier would otherwise ignore.
fn pss(value: &Any<'_>) -> DriverResult<()> {
    if value.header.class() != Class::Universal
        || value.tag() != Tag::Sequence
        || !value.header.is_constructed()
    {
        return Err(config_error("RSA-PSS parameters must be a DER sequence"));
    }
    let mut remaining = value.data;
    let mut previous = None;
    while !remaining.is_empty() {
        let (rest, field) =
            parse_der(remaining).map_err(|_| config_error("RSA-PSS parameter DER is malformed"))?;
        let tag = field.header.tag().0;
        if field.header.class() != Class::ContextSpecific
            || !field.header.is_constructed()
            || tag > 3
            || previous.is_some_and(|previous| tag <= previous)
            || rest.len() >= remaining.len()
        {
            return Err(config_error(
                "RSA-PSS parameters contain duplicate, unordered or unknown fields",
            ));
        }
        previous = Some(tag);
        remaining = rest;
    }
    let parameters = RsaSsaPssParams::try_from(value)
        .map_err(|_| config_error("RSA-PSS parameters are invalid"))?;
    let hash = parameters
        .hash_algorithm()
        .ok_or_else(|| config_error("RSA-PSS requires an explicit strong digest"))?;
    if hash.parameters.as_ref().is_some_and(|value| !null(value)) {
        return Err(config_error("RSA-PSS digest parameters are invalid"));
    }
    let digest_bytes = if hash.algorithm == OID_NIST_HASH_SHA256 {
        32
    } else if hash.algorithm == OID_NIST_HASH_SHA384 {
        48
    } else if hash.algorithm == OID_NIST_HASH_SHA512 {
        64
    } else {
        return Err(config_error("RSA-PSS digest is unsupported or weak"));
    };
    let mask = parameters
        .mask_gen_algorithm_raw()
        .ok_or_else(|| config_error("RSA-PSS requires explicit MGF1 parameters"))?;
    if mask.algorithm.to_id_string() != "1.2.840.113549.1.1.8" {
        return Err(config_error("RSA-PSS mask algorithm must be MGF1"));
    }
    let mask_parameters = mask
        .parameters
        .as_ref()
        .ok_or_else(|| config_error("RSA-PSS MGF1 digest is absent"))?;
    if mask_parameters.header.class() != Class::Universal
        || mask_parameters.tag() != Tag::Sequence
        || !mask_parameters.header.is_constructed()
    {
        return Err(config_error(
            "RSA-PSS MGF1 digest must be a DER algorithm identifier",
        ));
    }
    let (remaining, mask_hash) = Oid::from_der(mask_parameters.data)
        .map_err(|_| config_error("RSA-PSS MGF1 digest is invalid"))?;
    if !remaining.is_empty() {
        let (remaining, parameter) = Any::from_der(remaining)
            .map_err(|_| config_error("RSA-PSS MGF1 digest parameters are invalid"))?;
        if !remaining.is_empty() || !null(&parameter) {
            return Err(config_error(
                "RSA-PSS MGF1 digest has trailing or unsupported parameters",
            ));
        }
    }
    if mask_hash != hash.algorithm
        || parameters.salt_length() != digest_bytes
        || parameters.trailer_field() != 1
    {
        return Err(config_error(
            "RSA-PSS digest, MGF1, salt or trailer does not match the verification primitive",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustls::pki_types::CertificateDer;
    use std::{
        error::Error,
        time::{Duration, Instant},
    };
    use x509_parser::{parse_x509_certificate, revocation_list::CertificateRevocationList};

    type Result<T> = std::result::Result<T, Box<dyn Error>>;

    /// Only public fixtures are persisted; the reference OpenSSL CA key is never in the repo.
    fn public_fixture(input: &[u8], role: ng_gateway_pki::pem::Role) -> Result<Vec<u8>> {
        let document = ng_gateway_pki::pem::Document::parse(
            input,
            role,
            ng_gateway_pki::pem::Limits {
                encoded_bytes: input.len(),
                decoded_block_bytes: input.len(),
                decoded_total_bytes: input.len(),
                blocks: 1,
            },
        )?;
        let block = document
            .blocks()
            .next()
            .ok_or("public fixture is empty")??;
        let mut output = vec![0; block.decoded_len()];
        block.decode_into(&mut output)?;
        Ok(output)
    }

    fn issuer() -> Result<CertificateDer<'static>> {
        Ok(CertificateDer::from(public_fixture(
            include_bytes!("../../tests/fixtures/tls/signature-issuer.pem"),
            ng_gateway_pki::pem::Role::Certificates,
        )?))
    }

    fn crl(input: &[u8]) -> Result<Vec<u8>> {
        public_fixture(input, ng_gateway_pki::pem::Role::RevocationLists)
    }

    #[test]
    fn genuine_legacy_sha1_signature_cannot_produce_authenticated_generation() -> Result<()> {
        let issuer = issuer()?;
        let (_, certificate) = parse_x509_certificate(issuer.as_ref())?;
        let original = crl(include_bytes!(
            "../../tests/fixtures/tls/legacy-sha1.crl.pem"
        ))?;
        let (_, crl) = CertificateRevocationList::from_der(&original)?;
        // The convenience verifier really accepts this signed fixture; our policy must not.
        crl.verify_signature(certificate.public_key())?;
        assert!(
            matches!(super::super::revocation::authenticate(&crl, &original, &[issuer], Instant::now()+Duration::from_secs(1)),
            Err(ng_gateway_sdk::error::DriverError::ConfigurationError(message)) if message.contains("weak material signature"))
        );
        Ok(())
    }

    #[test]
    fn genuine_sha256_pss_signature_checks_declarations_and_all_primitive_parameters() -> Result<()>
    {
        let issuer = issuer()?;
        let (_, certificate) = parse_x509_certificate(issuer.as_ref())?;
        let original = crl(include_bytes!(
            "../../tests/fixtures/tls/sha256-pss.crl.pem"
        ))?;
        let (_, mut crl) = CertificateRevocationList::from_der(&original)?;
        crl.verify_signature(certificate.public_key())?;
        validate(&crl.tbs_cert_list.signature, &crl.signature_algorithm)?;
        super::super::revocation::authenticate(
            &crl,
            &original,
            std::slice::from_ref(&issuer),
            Instant::now() + Duration::from_secs(1),
        )?;
        let parameters = crl
            .signature_algorithm
            .parameters
            .as_mut()
            .ok_or("PSS fixture parameters")?;
        let mut changed = parameters.data.to_vec();
        let sha256 = [0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x02, 0x01];
        let position = changed
            .windows(sha256.len())
            .enumerate()
            .filter_map(|(position, bytes)| (bytes == sha256).then_some(position))
            .nth(1)
            .ok_or("MGF1 digest fixture")?;
        changed[position + sha256.len() - 1] = 2; // SHA-384 MGF1 with a SHA-256 signing digest.
        parameters.data = &changed;
        // The old convenience verifier ignores this changed declaration and still succeeds.
        crl.verify_signature(certificate.public_key())?;
        assert!(validate(&crl.tbs_cert_list.signature, &crl.signature_algorithm).is_err());
        assert!(
            matches!(validate(&crl.signature_algorithm, &crl.signature_algorithm),
            Err(ng_gateway_sdk::error::DriverError::ConfigurationError(message)) if message.contains("verification primitive"))
        );
        Ok(())
    }

    #[test]
    fn convenience_verification_cannot_ignore_a_mislabeled_issuer_key() -> Result<()> {
        let issuer = issuer()?;
        let (_, certificate) = parse_x509_certificate(issuer.as_ref())?;
        let original = crl(include_bytes!(
            "../../tests/fixtures/tls/sha256-pss.crl.pem"
        ))?;
        let (_, crl) = CertificateRevocationList::from_der(&original)?;
        let mut key = certificate.public_key().clone();
        key.algorithm.algorithm = OID_KEY_TYPE_EC_PUBLIC_KEY;
        crl.verify_signature(&key)?;
        assert!(matches_key(&crl.signature_algorithm, &key).is_err());
        Ok(())
    }

    #[test]
    fn pss_trailing_unknown_fields_cannot_be_silently_skipped() -> Result<()> {
        let original = crl(include_bytes!(
            "../../tests/fixtures/tls/sha256-pss.crl.pem"
        ))?;
        let (_, mut crl) = CertificateRevocationList::from_der(&original)?;
        let parameters = crl
            .signature_algorithm
            .parameters
            .as_mut()
            .ok_or("PSS fixture parameters")?;
        let mut changed = parameters.data.to_vec();
        changed.extend_from_slice(&[0xa4, 0x02, 0x05, 0x00]);
        parameters.data = &changed;
        assert!(
            matches!(validate(&crl.signature_algorithm, &crl.signature_algorithm),
            Err(ng_gateway_sdk::error::DriverError::ConfigurationError(message)) if message.contains("unknown fields"))
        );
        Ok(())
    }
}
