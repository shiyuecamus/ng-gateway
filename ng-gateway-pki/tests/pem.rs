use ng_gateway_pki::pem::{Document, Error, Kind, Limits, Role};

fn limits() -> Limits {
    Limits {
        encoded_bytes: 4096,
        decoded_block_bytes: 1024,
        decoded_total_bytes: 2048,
        blocks: 16,
    }
}
fn pem(label: &str, body: &str, ending: &str) -> String {
    format!("-----BEGIN {label}-----{ending}{body}{ending}-----END {label}-----{ending}")
}

#[test]
fn all_supported_private_formats_decode_into_exact_original_destination() -> Result<(), Error> {
    for (label, kind) in [
        ("PRIVATE KEY", Kind::Pkcs8PrivateKey),
        ("RSA PRIVATE KEY", Kind::Pkcs1PrivateKey),
        ("EC PRIVATE KEY", Kind::Sec1PrivateKey),
    ] {
        let input = pem(label, "AQID", "\n");
        let document = Document::parse(input.as_bytes(), Role::PrivateKey, limits())?;
        let block = document.blocks().next().ok_or(Error::Empty)??;
        assert_eq!(block.kind(), kind);
        let mut output = [0xff; 3];
        let ptr = output.as_ptr();
        let decoded = block.decode_into(&mut output)?;
        assert_eq!(decoded, [1, 2, 3]);
        assert_eq!(ptr, decoded.as_ptr());
    }
    Ok(())
}

#[test]
fn complete_mixed_key_file_is_rejected_before_a_native_key_can_be_selected() {
    for first in ["PRIVATE KEY", "RSA PRIVATE KEY", "EC PRIVATE KEY"] {
        for second in ["PRIVATE KEY", "RSA PRIVATE KEY", "EC PRIVATE KEY"] {
            let input = pem(first, "AQID", "\n") + &pem(second, "AQID", "\n");
            assert!(matches!(
                Document::parse(input.as_bytes(), Role::PrivateKey, limits()),
                Err(Error::BlockLimit)
            ));
        }
    }
}

#[test]
fn public_chain_and_crl_documents_have_complete_counts_and_decoded_sum() -> Result<(), Error> {
    for (label, role) in [
        ("CERTIFICATE", Role::Certificates),
        ("X509 CRL", Role::RevocationLists),
    ] {
        let input = pem(label, "AQID", "\n") + "\t\n" + &pem(label, "BAUG", "\r\n");
        let document = Document::parse(input.as_bytes(), role, limits())?;
        assert_eq!(document.block_count(), 2);
        assert_eq!(document.decoded_len(), 6);
        let mut decoded = Vec::new();
        for block in document.blocks() {
            let mut out = [0; 3];
            decoded.extend_from_slice(block?.decode_into(&mut out)?);
        }
        assert_eq!(decoded, [1, 2, 3, 4, 5, 6]);
    }
    Ok(())
}

#[test]
fn unknown_or_cross_role_blocks_never_disappear_during_selection() {
    for role in [
        Role::Certificates,
        Role::PrivateKey,
        Role::EncryptedPrivateKey,
        Role::RevocationLists,
    ] {
        for label in [
            "CERTIFICATE",
            "PRIVATE KEY",
            "RSA PRIVATE KEY",
            "EC PRIVATE KEY",
            "X509 CRL",
            "PUBLIC KEY",
            "UNKNOWN",
            "ENCRYPTED PRIVATE KEY",
        ] {
            let input = pem(label, "AQID", "\n");
            let expected = match role {
                Role::Certificates => label == "CERTIFICATE",
                Role::EncryptedPrivateKey => label == "ENCRYPTED PRIVATE KEY",
                Role::PrivateKey => {
                    ["PRIVATE KEY", "RSA PRIVATE KEY", "EC PRIVATE KEY"].contains(&label)
                }
                Role::RevocationLists => label == "X509 CRL",
                Role::Identity => false,
            };
            assert_eq!(
                Document::parse(input.as_bytes(), role, limits()).is_ok(),
                expected
            );
        }
    }
    let input = pem("CERTIFICATE", "AQID", "\n") + &pem("UNKNOWN", "AQID", "\n");
    assert!(matches!(
        Document::parse(input.as_bytes(), Role::Certificates, limits()),
        Err(Error::Role)
    ));
}

#[test]
fn encrypted_private_key_is_single_and_excluded_from_identity() -> Result<(), Error> {
    let encrypted = pem("ENCRYPTED PRIVATE KEY", "AQID", "\n");
    let parsed = Document::parse(encrypted.as_bytes(), Role::EncryptedPrivateKey, limits())?;
    let block = parsed.blocks().next().ok_or(Error::Empty)??;
    assert_eq!(block.kind(), Kind::EncryptedPkcs8PrivateKey);
    let mut output = [0u8; 3];
    assert_eq!(block.decode_into(&mut output)?, [1, 2, 3]);
    let duplicate = encrypted.clone() + &encrypted;
    assert!(matches!(
        Document::parse(duplicate.as_bytes(), Role::EncryptedPrivateKey, limits()),
        Err(Error::BlockLimit)
    ));
    let identity = pem("CERTIFICATE", "AQID", "\n") + &encrypted;
    assert!(matches!(
        Document::parse(identity.as_bytes(), Role::Identity, limits()),
        Err(Error::Role)
    ));
    Ok(())
}

#[test]
fn prefix_suffix_nested_mismatched_and_truncated_content_is_rejected() {
    let valid = pem("CERTIFICATE", "AQID", "\n");
    for input in [format!("private-input{valid}"),format!("{valid}private-input"),format!("\u{feff}{valid}"),valid.replace("END CERTIFICATE","END PRIVATE KEY"),valid.replace("END CERTIFICATE-----","END CERTIFICATE-----suffix"),"-----BEGIN CERTIFICATE-----\nAQID\n".into(),"-----BEGIN CERTIFICATE-----\n-----BEGIN CERTIFICATE-----\nAQID\n-----END CERTIFICATE-----\n".into()] {
        assert!(Document::parse(input.as_bytes(),Role::Certificates,limits()).is_err());
    }
}

#[test]
fn exact_input_der_sum_and_count_bounds_reject_the_first_excess() -> Result<(), Error> {
    let one = pem("CERTIFICATE", "AQID", "\n");
    let two = one.clone() + &one;
    let exact = Limits {
        encoded_bytes: two.len(),
        decoded_block_bytes: 3,
        decoded_total_bytes: 6,
        blocks: 2,
    };
    assert_eq!(
        Document::parse(two.as_bytes(), Role::Certificates, exact)?.block_count(),
        2
    );
    for bound in [
        Limits {
            encoded_bytes: two.len() - 1,
            ..exact
        },
        Limits {
            decoded_block_bytes: 2,
            ..exact
        },
        Limits {
            decoded_total_bytes: 5,
            ..exact
        },
        Limits { blocks: 1, ..exact },
    ] {
        assert!(Document::parse(two.as_bytes(), Role::Certificates, bound).is_err());
    }
    assert!(matches!(
        Document::parse(
            one.as_bytes(),
            Role::Certificates,
            Limits { blocks: 0, ..exact }
        ),
        Err(Error::BlockLimit)
    ));
    Ok(())
}

#[test]
fn decode_failure_erases_every_caller_destination_byte() -> Result<(), Error> {
    for body in ["AQIDA%IDAQIDAQID", "A%IDAQIDAQIDAQID"] {
        let input = pem("PRIVATE KEY", body, "\n");
        let document = Document::parse(input.as_bytes(), Role::PrivateKey, limits())?;
        let block = document.blocks().next().ok_or(Error::Empty)??;
        let mut output = vec![0x99; block.decoded_len()];
        assert!(block.decode_into(&mut output).is_err());
        assert!(output.iter().all(|b| *b == 0));
    }
    Ok(())
}

#[test]
fn wrong_destination_extent_is_rejected_and_cleared() -> Result<(), Error> {
    let input = pem("PRIVATE KEY", "AQID", "\n");
    let document = Document::parse(input.as_bytes(), Role::PrivateKey, limits())?;
    for length in [0, 2, 4, 16] {
        let mut output = vec![0x99; length];
        let block = document.blocks().next().ok_or(Error::Empty)??;
        assert_eq!(block.decode_into(&mut output), Err(Error::OutputLength));
        assert!(output.iter().all(|b| *b == 0));
    }
    Ok(())
}

#[test]
fn newline_conventions_and_public_line_widths_preserve_exact_octets() -> Result<(), Error> {
    for end in ["\n", "\r\n", "\r"] {
        for width in [4, 64, 76] {
            let body = vec!["AQID"; width / 4].join("");
            let text = format!("{body}{end}{body}");
            let input = pem("CERTIFICATE", &text, end);
            let document = Document::parse(input.as_bytes(), Role::Certificates, limits())?;
            let block = document.blocks().next().ok_or(Error::Empty)??;
            let mut out = vec![0; block.decoded_len()];
            block.decode_into(&mut out)?;
            assert_eq!(out, [1, 2, 3].repeat(width / 2));
        }
    }
    Ok(())
}

#[test]
fn debug_and_errors_do_not_echo_material_or_unknown_labels() -> Result<(), Error> {
    let input = pem("PRIVATE KEY", "c2VjcmV0", "\n");
    let doc = Document::parse(input.as_bytes(), Role::PrivateKey, limits())?;
    let block = doc.blocks().next().ok_or(Error::Empty)??;
    assert!(!format!("{doc:?} {block:?}").contains("c2VjcmV0"));
    let bad = pem("PRIVATE-SENSITIVE-LABEL", "AQID", "\n");
    let error = Document::parse(bad.as_bytes(), Role::PrivateKey, limits())
        .err()
        .ok_or(Error::Empty)?;
    assert!(!error.to_string().contains("SENSITIVE"));
    Ok(())
}

#[test]
fn malformed_final_quantum_is_rejected_before_a_destination_is_allocated() {
    for body in ["AQID%QID", "AQIDAQI%", "AQIDAR=="] {
        let input = pem("PRIVATE KEY", body, "\n");
        assert!(matches!(
            Document::parse(input.as_bytes(), Role::PrivateKey, limits()),
            Err(Error::Decode)
        ));
    }
}

#[test]
fn identity_framing_admits_a_complete_chain_then_exactly_one_supported_key() -> Result<(), Error> {
    for (label, kind) in [
        ("PRIVATE KEY", Kind::Pkcs8PrivateKey),
        ("RSA PRIVATE KEY", Kind::Pkcs1PrivateKey),
        ("EC PRIVATE KEY", Kind::Sec1PrivateKey),
    ] {
        let input = pem("CERTIFICATE", "AQID", "\n")
            + &pem("CERTIFICATE", "BAUG", "\r\n")
            + &pem(label, "BwgJ", "\n");
        let bounds = Limits {
            encoded_bytes: input.len(),
            decoded_block_bytes: 3,
            decoded_total_bytes: 9,
            blocks: 3,
        };
        let document = Document::parse(input.as_bytes(), Role::Identity, bounds)?;
        let kinds = document
            .blocks()
            .map(|block| block.map(|block| block.kind()))
            .collect::<Result<Vec<_>, Error>>()?;
        assert_eq!(kinds, [Kind::Certificate, Kind::Certificate, kind]);
        assert_eq!(document.decoded_len(), 9);
        for (bounds, expected) in [
            (
                Limits {
                    encoded_bytes: input.len() - 1,
                    ..bounds
                },
                Error::InputLimit,
            ),
            (
                Limits {
                    decoded_block_bytes: 2,
                    ..bounds
                },
                Error::DecodedLimit,
            ),
            (
                Limits {
                    decoded_total_bytes: 8,
                    ..bounds
                },
                Error::DecodedLimit,
            ),
            (
                Limits {
                    blocks: 2,
                    ..bounds
                },
                Error::BlockLimit,
            ),
        ] {
            assert_eq!(
                Document::parse(input.as_bytes(), Role::Identity, bounds).err(),
                Some(expected)
            );
        }
    }
    Ok(())
}

#[test]
fn identity_framing_rejects_missing_reordered_extra_keys_and_cross_role_content() {
    let certificate = pem("CERTIFICATE", "AQID", "\n");
    let key = pem("PRIVATE KEY", "BAUG", "\n");
    for (input, expected) in [
        (certificate.clone(), Error::Role),
        (key.clone(), Error::Role),
        (key.clone() + &certificate, Error::Role),
        (certificate.clone() + &key + &certificate, Error::Role),
        (
            certificate.clone() + &key + &pem("RSA PRIVATE KEY", "BwgJ", "\n"),
            Error::BlockLimit,
        ),
        (
            certificate.clone() + &key + &pem("X509 CRL", "BwgJ", "\n"),
            Error::Role,
        ),
        (
            certificate.clone() + &pem("ENCRYPTED PRIVATE KEY", "BAUG", "\n"),
            Error::Role,
        ),
        (
            certificate + &key + "foreign-trailing-content",
            Error::Framing,
        ),
    ] {
        assert_eq!(
            Document::parse(input.as_bytes(), Role::Identity, limits()).err(),
            Some(expected)
        );
    }
}
