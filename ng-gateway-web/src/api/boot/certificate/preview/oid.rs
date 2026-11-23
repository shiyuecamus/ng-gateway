//! Immutable labels from the locked oid-registry0.8.1 dataset and x509-parser0.18.1 display policy.
// Full upstream MIT notice: ../../../../../OID-REGISTRY-NOTICE
// Dataset SHA256: 9de4929271f31ef0b5bd28830e87ae5d4376c7d04be3fab99ad4957d5e8c618f

use x509_parser::oid_registry::{asn1_rs::oid, Oid};

/// Sorted DER OID content and literal labels live in the process image, without a lazy map.
static LABELS: [(Oid<'static>, &str); 149] = [
    (oid! {0.9.2342.19200300.100.1.1}, "uid"),
    (oid! {0.9.2342.19200300.100.1.25}, "DC"),
    (oid! {1.2.643.2.2.3}, "id-GostR3411-94-with-GostR3410-2001"),
    (oid! {1.2.643.2.2.19}, "gostR3410-2001"),
    (oid! {1.2.643.7.1.1.1.1}, "gost3410-2012-256"),
    (oid! {1.2.643.7.1.1.1.2}, "gost3410-2012-512"),
    (
        oid! {1.2.643.7.1.1.3.2},
        "id-tc26-signwithdigest-gost3410-12-256",
    ),
    (
        oid! {1.2.643.7.1.1.3.3},
        "id-tc26-signwithdigest-gost3410-12-512",
    ),
    (oid! {1.2.840.113549.1.1.1}, "rsaEncryption"),
    (oid! {1.2.840.113549.1.1.2}, "md2WithRSAEncryption"),
    (oid! {1.2.840.113549.1.1.3}, "md4WithRSAEncryption"),
    (oid! {1.2.840.113549.1.1.4}, "md5WithRSAEncryption"),
    (oid! {1.2.840.113549.1.1.5}, "sha1WithRSAEncryption"),
    (oid! {1.2.840.113549.1.1.8}, "id-mgf1"),
    (oid! {1.2.840.113549.1.1.10}, "rsassa-pss"),
    (oid! {1.2.840.113549.1.1.11}, "sha256WithRSAEncryption"),
    (oid! {1.2.840.113549.1.1.12}, "sha384WithRSAEncryption"),
    (oid! {1.2.840.113549.1.1.13}, "sha512WithRSAEncryption"),
    (oid! {1.2.840.113549.1.1.14}, "sha224WithRSAEncryption"),
    (oid! {1.2.840.113549.1.7.1}, "pkcs7-data"),
    (oid! {1.2.840.113549.1.7.2}, "pkcs7-signedData"),
    (oid! {1.2.840.113549.1.7.3}, "pkcs7-envelopedData"),
    (oid! {1.2.840.113549.1.7.4}, "pkcs7-signedAndEnvelopedData"),
    (oid! {1.2.840.113549.1.7.5}, "pkcs7-digestedData"),
    (oid! {1.2.840.113549.1.7.6}, "pkcs7-encryptedData"),
    (oid! {1.2.840.113549.1.9.1}, "Email"),
    (oid! {1.2.840.113549.1.9.2}, "unstructuredName"),
    (oid! {1.2.840.113549.1.9.3}, "contentType"),
    (oid! {1.2.840.113549.1.9.4}, "id-messageDigest"),
    (oid! {1.2.840.113549.1.9.5}, "signing-time"),
    (oid! {1.2.840.113549.1.9.7}, "challengePassword"),
    (oid! {1.2.840.113549.1.9.14}, "extensionRequest"),
    (oid! {1.2.840.113549.1.9.15}, "smimeCapabilities"),
    (oid! {1.2.840.113549.1.9.20}, "friendlyName"),
    (oid! {1.2.840.113549.1.12}, "pkcs-12"),
    (oid! {1.2.840.113549.1.12.1}, "pkcs-12PbeIds"),
    (oid! {1.2.840.113549.1.12.1.1}, "pbeWithSHAAnd128BitRC4"),
    (oid! {1.2.840.113549.1.12.1.2}, "pbeWithSHAAnd40BitRC4"),
    (
        oid! {1.2.840.113549.1.12.1.3},
        "pbeWithSHAAnd3-KeyTripleDES-CBC",
    ),
    (
        oid! {1.2.840.113549.1.12.1.4},
        "pbeWithSHAAnd2-KeyTripleDES-CBC",
    ),
    (oid! {1.2.840.113549.1.12.1.5}, "pbeWithSHAAnd128BitRC2-CBC"),
    (oid! {1.2.840.113549.1.12.1.6}, "pbeWithSHAAnd40BitRC2-CBC"),
    (oid! {1.2.840.10040.4.1}, "id-dsa"),
    (oid! {1.2.840.10040.4.3}, "dsa-with-sha1"),
    (oid! {1.2.840.10045.2.1}, "id-ecPublicKey"),
    (oid! {1.2.840.10045.3.1.7}, "prime256v1"),
    (oid! {1.2.840.10045.4.3.1}, "ecdsa-with-SHA224"),
    (oid! {1.2.840.10045.4.3.2}, "ecdsa-with-SHA256"),
    (oid! {1.2.840.10045.4.3.3}, "ecdsa-with-SHA384"),
    (oid! {1.2.840.10045.4.3.4}, "ecdsa-with-SHA512"),
    (oid! {1.3.6.1.4.1.311.60.2.1.1}, "msJurisdictionLocality"),
    (
        oid! {1.3.6.1.4.1.311.60.2.1.2},
        "msJurisdictionStateOrProvince",
    ),
    (oid! {1.3.6.1.4.1.311.60.2.1.3}, "msJurisdictionCountry"),
    (oid! {1.3.6.1.4.1.11129.2.4.2}, "ctSCTList"),
    (oid! {1.3.6.1.5.5.7.1.1}, "authorityInfoAccess"),
    (oid! {1.3.6.1.5.5.7.1.11}, "subjectInfoAccess"),
    (oid! {1.3.6.1.5.5.7.48.1}, "id-ad-ocsp"),
    (oid! {1.3.6.1.5.5.7.48.2}, "id-ad-caIssuers"),
    (oid! {1.3.6.1.5.5.7.48.3}, "id-ad-timestamping"),
    (oid! {1.3.6.1.5.5.7.48.4}, "id-ad-dvcs"),
    (oid! {1.3.6.1.5.5.7.48.5}, "id-ad-caRepository"),
    (oid! {1.3.6.1.5.5.7.48.6}, "id-ad-http-certs"),
    (oid! {1.3.6.1.5.5.7.48.7}, "id-ad-http-crls"),
    (oid! {1.3.6.1.5.5.7.48.10}, "id-ad-rpki-manifest"),
    (oid! {1.3.6.1.5.5.7.48.11}, "id-ad-signed-object"),
    (oid! {1.3.6.1.5.5.7.48.12}, "id-ad-cmc"),
    (oid! {1.3.6.1.5.5.7.48.13}, "id-ad-rpki-notify"),
    (oid! {1.3.6.1.5.5.7.48.14}, "id-ad-stirTNList"),
    (oid! {1.3.14.3.2.25}, "md5WithRSASignature"),
    (oid! {1.3.14.3.2.26}, "id-SHA1"),
    (oid! {1.3.14.3.2.29}, "sha1WithRSAEncryption"),
    (oid! {1.3.36.3.3.1.2}, "rsaSignatureWithripemd160"),
    (oid! {1.3.101.112}, "ed25519"),
    (oid! {1.3.101.113}, "ed448"),
    (oid! {1.3.132.0.34}, "secp384r1"),
    (oid! {1.3.132.0.35}, "secp521r1"),
    (
        oid! {1.3.133.16.840.63.0.2},
        "dhSinglePass-stdDH-sha1kdf-scheme",
    ),
    (oid! {2.5.4}, "x509"),
    (oid! {2.5.4.0}, "objectClass"),
    (oid! {2.5.4.1}, "aliasedEntryName"),
    (oid! {2.5.4.2}, "knowledgeInformation"),
    (oid! {2.5.4.3}, "CN"),
    (oid! {2.5.4.4}, "surname"),
    (oid! {2.5.4.5}, "serialNumber"),
    (oid! {2.5.4.6}, "C"),
    (oid! {2.5.4.7}, "L"),
    (oid! {2.5.4.8}, "ST"),
    (oid! {2.5.4.9}, "streetAddress"),
    (oid! {2.5.4.10}, "O"),
    (oid! {2.5.4.11}, "OU"),
    (oid! {2.5.4.12}, "title"),
    (oid! {2.5.4.13}, "description"),
    (oid! {2.5.4.14}, "searchGuide"),
    (oid! {2.5.4.15}, "businessCategory"),
    (oid! {2.5.4.16}, "postalAddress"),
    (oid! {2.5.4.17}, "postalCode"),
    (oid! {2.5.4.41}, "name"),
    (oid! {2.5.4.42}, "givenName"),
    (oid! {2.5.4.43}, "initials"),
    (oid! {2.5.4.44}, "generationQualifier"),
    (oid! {2.5.4.45}, "uniqueIdentifier"),
    (oid! {2.5.4.46}, "dnQualifier"),
    (oid! {2.5.29.1}, "oldAuthorityKeyIdentifier"),
    (oid! {2.5.29.2}, "oldKeyAttributes"),
    (oid! {2.5.29.3}, "oldCertificatePolicies"),
    (oid! {2.5.29.4}, "oldKeyUsage"),
    (oid! {2.5.29.5}, "oldPolicyMapping"),
    (oid! {2.5.29.6}, "oldSubtreesConstraint"),
    (oid! {2.5.29.7}, "oldSubjectAltNAme"),
    (oid! {2.5.29.8}, "oldIssuerAltNAme"),
    (oid! {2.5.29.14}, "subjectKeyIdentifier"),
    (oid! {2.5.29.15}, "keyUsage"),
    (oid! {2.5.29.16}, "privateKeyUsagePeriod"),
    (oid! {2.5.29.17}, "subjectAltName"),
    (oid! {2.5.29.18}, "issuerAltName"),
    (oid! {2.5.29.19}, "basicConstraints"),
    (oid! {2.5.29.20}, "crlNumber"),
    (oid! {2.5.29.21}, "reasonCode"),
    (oid! {2.5.29.23}, "holdInstructionCode"),
    (oid! {2.5.29.24}, "invalidityDate"),
    (oid! {2.5.29.27}, "deltaCRLIndicator"),
    (oid! {2.5.29.28}, "issuerDistributionPoint"),
    (oid! {2.5.29.29}, "issuer"),
    (oid! {2.5.29.30}, "nameConstraints"),
    (oid! {2.5.29.31}, "crlDistributionPoints"),
    (oid! {2.5.29.32}, "certificatePolicies"),
    (oid! {2.5.29.33}, "policyMappings"),
    (oid! {2.5.29.35}, "authorityKeyIdentifier"),
    (oid! {2.5.29.36}, "policyConstraints"),
    (oid! {2.5.29.37}, "extendedKeyUsage"),
    (oid! {2.5.29.46}, "freshestCRL"),
    (oid! {2.5.29.54}, "inhibitAnyPolicy"),
    (oid! {2.16.840.1.101.3.4.1.42}, "aes-256-cbc"),
    (oid! {2.16.840.1.101.3.4.2.1}, "sha256"),
    (oid! {2.16.840.1.101.3.4.2.2}, "sha384"),
    (oid! {2.16.840.1.101.3.4.2.3}, "sha512"),
    (oid! {2.16.840.1.113730.1.1}, "nsCertType"),
    (oid! {2.16.840.1.113730.1.2}, "nsBaseURL"),
    (oid! {2.16.840.1.113730.1.3}, "nsRevocationURL"),
    (oid! {2.16.840.1.113730.1.4}, "nsCARevocationURL"),
    (oid! {2.16.840.1.113730.1.5}, "nsCACRLURL"),
    (oid! {2.16.840.1.113730.1.6}, "nsCACertURL"),
    (oid! {2.16.840.1.113730.1.7}, "nsRenewalURL"),
    (oid! {2.16.840.1.113730.1.8}, "nsCAPolicyURL"),
    (oid! {2.16.840.1.113730.1.9}, "nsHomepageURL"),
    (oid! {2.16.840.1.113730.1.10}, "nsEntityLogo"),
    (oid! {2.16.840.1.113730.1.11}, "nsUserPicture"),
    (oid! {2.16.840.1.113730.1.12}, "nsSSLServerName"),
    (oid! {2.16.840.1.113730.1.13}, "nsComment"),
];

/// Return the established short name without initializing an owned registry.
pub(super) fn short_name(oid: &[u8]) -> Option<&'static str> {
    LABELS
        .binary_search_by(|(known, _)| known.as_bytes().cmp(oid))
        .ok()
        .map(|index| LABELS[index].1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use x509_parser::objects::{oid2abbrev, oid_registry};

    /// Compare every old registry entry and every literal with the independent legacy display contract.
    #[test]
    fn static_labels_preserve_the_complete_pinned_registry() {
        let registry = oid_registry();
        for (oid, _) in registry.iter() {
            assert_eq!(short_name(oid.as_bytes()), oid2abbrev(oid, registry).ok());
        }
        for (oid, label) in &LABELS {
            assert_eq!(Some(*label), oid2abbrev(oid, registry).ok());
        }
        for pair in LABELS.windows(2) {
            assert!(pair[0].0.as_bytes() < pair[1].0.as_bytes());
        }
        assert!(short_name(&[0x2a, 3, 4]).is_none());
    }
}
