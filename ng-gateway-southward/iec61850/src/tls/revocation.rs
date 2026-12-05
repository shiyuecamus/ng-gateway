//! Authenticate complete issuer scopes and preserve RFC 5280 generation ordering.

use crate::{config::config_error, tls::signature};
use der_parser::der::parse_der_integer;
use ng_gateway_sdk::{
    error::DriverResult,
    revocation::{CrlGeneration, CrlNumber},
};
use rustls::pki_types::CertificateDer;
use sha2::{Digest, Sha256};
use std::{collections::BTreeSet, time::Instant};
use x509_parser::{
    extensions::ParsedExtension, parse_x509_certificate, revocation_list::CertificateRevocationList,
};

/// A complete CA scope is accepted only from an explicitly pinned matching signing authority.
pub(super) fn authenticate(
    crl: &CertificateRevocationList<'_>,
    original: &[u8],
    issuers: &[CertificateDer<'_>],
    deadline: Instant,
) -> DriverResult<CrlGeneration> {
    signature::validate(&crl.tbs_cert_list.signature, &crl.signature_algorithm)?;
    let mut seen = BTreeSet::new();
    let mut number = None;
    let mut key_identifier = None;
    for extension in crl.extensions() {
        let oid = extension.oid.to_id_string();
        if !seen.insert(oid.clone()) {
            return Err(config_error("CRL repeats an extension identity"));
        }
        if oid == "2.5.29.27" || oid == "2.5.29.28" {
            return Err(config_error(
                "delta, indirect and partitioned CRL scopes are unsupported",
            ));
        }
        match extension.parsed_extension() {
            ParsedExtension::CRLNumber(_) if !extension.critical => {
                number = Some(parse_number(extension.value)?)
            }
            ParsedExtension::AuthorityKeyIdentifier(identifier) if !extension.critical => {
                key_identifier = identifier
                    .key_identifier
                    .as_ref()
                    .map(|identifier| identifier.0)
            }
            ParsedExtension::ParseError { .. } | ParsedExtension::Unparsed => {
                return Err(config_error("CRL extension is malformed or unparsed"))
            }
            _ if extension.critical => {
                return Err(config_error("CRL has an unsupported critical extension"))
            }
            _ => {}
        }
    }
    let number = number
        .ok_or_else(|| config_error("complete CRL requires a canonical 20-octet CRL number"))?;
    let key_identifier = key_identifier
        .ok_or_else(|| config_error("complete CRL requires authority key identifier"))?;
    let mut authenticated = None;
    for original_issuer in issuers {
        super::check_deadline(deadline)?;
        let (remaining, issuer) = parse_x509_certificate(original_issuer.as_ref())
            .map_err(|_| config_error("CRL signer certificate DER is invalid"))?;
        if !remaining.is_empty() || !issuer.is_ca() {
            return Err(config_error(
                "CRL signing authority must be a complete CA certificate",
            ));
        }
        let usage = issuer
            .key_usage()
            .map_err(|_| config_error("CRL signer key usage is invalid"))?
            .ok_or_else(|| config_error("CRL signer requires explicit cRLSign usage"))?;
        if !usage.value.crl_sign() {
            return Err(config_error("CRL signer does not permit cRLSign"));
        }
        if issuer.subject() != crl.issuer() {
            continue;
        }
        let matching=issuer.extensions().iter().any(|extension|matches!(extension.parsed_extension(),ParsedExtension::SubjectKeyIdentifier(identifier) if identifier.0==key_identifier));
        if !matching
            || !signature::matches_key(&crl.signature_algorithm, issuer.public_key())?
            || crl.verify_signature(issuer.public_key()).is_err()
        {
            continue;
        }
        let mut digest = Sha256::new();
        digest.update(b"ng:security:complete-ca-crl:1\0");
        for bytes in [issuer.public_key().raw, crl.issuer().as_raw()] {
            digest.update((bytes.len() as u64).to_be_bytes());
            digest.update(bytes);
        }
        let scope: [u8; 32] = digest.finalize().into();
        if authenticated.is_some_and(|previous| previous != scope) {
            return Err(config_error(
                "CRL has ambiguous authenticated issuer identity",
            ));
        }
        authenticated = Some(scope);
    }
    let scope = authenticated
        .ok_or_else(|| config_error("CRL signature has no matching pinned signing authority"))?;
    Ok(CrlGeneration {
        scope,
        number,
        fingerprint: Sha256::digest(original).into(),
        this_update: crl.last_update().timestamp(),
        next_update: crl
            .next_update()
            .ok_or_else(|| config_error("CRL nextUpdate is absent"))?
            .timestamp(),
    })
}

/// Parse strict positive DER INTEGER; the sign-padding octet does not truncate a 160-bit value.
fn parse_number(input: &[u8]) -> DriverResult<CrlNumber> {
    let (remaining, number) =
        parse_der_integer(input).map_err(|_| config_error("CRL number DER is malformed"))?;
    let bytes = number
        .as_slice()
        .map_err(|_| config_error("CRL number is not an INTEGER"))?;
    if !remaining.is_empty() || bytes.is_empty() || bytes[0] & 0x80 != 0 {
        return Err(config_error(
            "CRL number is negative or has trailing content",
        ));
    }
    let bytes = if bytes.len() > 1 && bytes[0] == 0 {
        if bytes[1] & 0x80 == 0 {
            return Err(config_error("CRL number DER has redundant sign padding"));
        }
        &bytes[1..]
    } else {
        bytes
    };
    CrlNumber::try_from(bytes).map_err(|cause| config_error(cause.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// DER sign padding preserves all 160 bits, while negative/ambiguous/oversized inputs fail.
    #[test]
    fn crl_number_preserves_full_unsigned_order_and_rejects_noncanonical_der() -> DriverResult<()> {
        let mut maximum = vec![0x02, 21, 0];
        maximum.extend_from_slice(&[0xff; 20]);
        let full = parse_number(&maximum)?;
        assert_eq!(full.to_string(), "ff".repeat(20));
        assert!(full > CrlNumber::try_from(&[0xff; 8][..])?);
        assert_eq!(full.to_string().parse::<CrlNumber>()?, full);
        for input in [
            vec![0x02, 1, 0x80],
            vec![0x02, 2, 0, 1],
            vec![0x02, 1, 1, 0],
            vec![0x02, 0],
        ] {
            assert!(parse_number(&input).is_err());
        }
        let mut too_large = vec![0x02, 22, 0];
        too_large.extend_from_slice(&[0xff; 21]);
        assert!(parse_number(&too_large).is_err());
        Ok(())
    }
}
