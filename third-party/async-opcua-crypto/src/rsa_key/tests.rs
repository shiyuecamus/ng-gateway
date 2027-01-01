use super::*;
use std::{error::Error as StdError, fs, path::Path, process::Command};

fn pem_key(key: &PrivateKey, scope: &DecodeScope) -> EncodingResult<Zeroizing<Vec<u8>>> {
    let der = key.pkcs8_der(scope)?;
    let count = pem_rfc7468::encoded_len("PRIVATE KEY", pem_rfc7468::LineEnding::LF, &der)
        .map_err(|_| invalid_key())?;
    let mut pem = Zeroizing::new(scope.vector::<u8>(count)?);
    pem.resize(count, 0);
    pem_rfc7468::encode("PRIVATE KEY", pem_rfc7468::LineEnding::LF, &der, &mut pem)
        .map_err(|_| invalid_key())?;
    Ok(pem)
}

#[test]
fn rsa_key_observers_keep_original_material_and_last_owner_credit() -> EncodingResult<()> {
    let root155 = ByteBudget::control_bytes().expect("test root layout");
    let budget = ByteBudget::try_new(root155.checked_add(1024 * 1024).expect("test quota total"))
        .expect("test budget admission");
    let key = PrivateKey::generate(2048, DecodeScope::new(&budget))?;
    let peer = key.clone();
    let retained = budget.used_bytes();
    assert_eq!(
        retained,
        root155 + std::mem::size_of::<PrivateMaterial>() + key.public_key_der().len(),
        "retained key record and actual canonical public DER lost original admission"
    );
    assert!(SharedDecoded::ptr_eq(&key.material, &peer.material));
    assert_eq!(
        key.public_key_der().as_ptr(),
        peer.public_key_der().as_ptr()
    );
    let pressure = budget
        .reserve(budget.limit() - retained)
        .ok_or_else(operation_failed)?;
    drop(key);
    let mut signature = [0; 256];
    assert_eq!(
        peer.sign(
            RsaSignatureAlgorithm::Pkcs1Sha256,
            b"last observer",
            &mut signature
        )?,
        256
    );
    assert_eq!(budget.used_bytes(), 1024 * 1024 + root155);
    drop(pressure);
    assert_eq!(budget.used_bytes(), retained);
    drop(peer);
    assert_eq!(budget.used_bytes(), root155);
    Ok(())
}

#[test]
fn rsa_import_accepts_both_complete_encodings_and_rejects_ambiguity(
) -> Result<(), Box<dyn StdError>> {
    let root156 = ByteBudget::control_bytes().expect("test root layout");
    let budget = ByteBudget::try_new(root156.checked_add(1024 * 1024).expect("test quota total"))
        .expect("test budget admission");
    let key = PrivateKey::generate(2048, DecodeScope::new(&budget))?;
    let temporary = DecodeScope::new(&budget);
    let der = key.pkcs8_der(&temporary)?;
    let pkcs8 = pkcs8::PrivateKeyInfo::from_der(&der)?;
    for (label, encoded) in [
        ("PRIVATE KEY", der.as_slice()),
        ("RSA PRIVATE KEY", pkcs8.private_key),
    ] {
        let count = pem_rfc7468::encoded_len(label, pem_rfc7468::LineEnding::LF, encoded)?;
        let mut pem = vec![0; count];
        pem_rfc7468::encode(label, pem_rfc7468::LineEnding::LF, encoded, &mut pem)?;
        let loaded = PrivateKey::from_pem(&pem, DecodeScope::new(&budget))?;
        assert_eq!(loaded.public_key_der(), key.public_key_der());
        drop(loaded);
        let baseline = budget.used_bytes();
        for bad in [
            [pem.as_slice(), b"garbage"].concat(),
            [pem.as_slice(), pem.as_slice()].concat(),
            pem[..pem.len() - 10].to_vec(),
        ] {
            assert!(PrivateKey::from_pem(&bad, DecodeScope::new(&budget)).is_err());
            assert_eq!(budget.used_bytes(), baseline);
        }
        let mut trailing_der = encoded.to_vec();
        trailing_der.push(0);
        let count = pem_rfc7468::encoded_len(label, pem_rfc7468::LineEnding::LF, &trailing_der)?;
        let mut pem = vec![0; count];
        pem_rfc7468::encode(label, pem_rfc7468::LineEnding::LF, &trailing_der, &mut pem)?;
        assert!(PrivateKey::from_pem(&pem, DecodeScope::new(&budget)).is_err());
    }
    Ok(())
}

#[test]
fn rsa_checked_layouts_and_short_signatures_never_panic() -> EncodingResult<()> {
    let root157 = ByteBudget::control_bytes().expect("test root layout");
    let budget = ByteBudget::try_new(root157.checked_add(1024 * 1024).expect("test quota total"))
        .expect("test budget admission");
    let key = PrivateKey::generate(2048, DecodeScope::new(&budget))?;
    assert!(key
        .sign(
            RsaSignatureAlgorithm::Pkcs1Sha256,
            b"message",
            &mut [0; 255]
        )
        .is_err());
    for algorithm in [
        RsaEncryptionAlgorithm::Pkcs1v15,
        RsaEncryptionAlgorithm::OaepSha1,
        RsaEncryptionAlgorithm::OaepSha256,
    ] {
        assert!(algorithm.plaintext_block_size(0).is_err());
        assert!(algorithm.ciphertext_size(256, usize::MAX).is_err());
        assert_eq!(algorithm.ciphertext_size(256, 0)?, 0);
    }
    assert!(PrivateKey::generate(512, DecodeScope::new(&budget)).is_err());
    assert!(PrivateKey::generate(
        2048,
        DecodeScope::new(&{
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(0).expect("test quota total"))
                .expect("test budget admission")
        })
    )
    .is_err());
    Ok(())
}

fn openssl(directory: &Path, args: &[&str]) -> Result<(), Box<dyn StdError>> {
    let output = Command::new("openssl")
        .args(args)
        .current_dir(directory)
        .output()?;
    if !output.status.success() {
        return Err(format!(
            "Independent OpenSSL command failed: {args:?}; status={}",
            output.status
        )
        .into());
    }
    Ok(())
}

#[test]
#[ignore = "Requires the independent OpenSSL CLI; run by the provider qualification gate"]
fn openssl_independent_rsa_and_certificate_interoperability() -> Result<(), Box<dyn StdError>> {
    let version = Command::new("openssl").args(["version", "-a"]).output()?;
    assert!(version.status.success());
    println!("Independent peer: {}", String::from_utf8(version.stdout)?);
    let root158 = ByteBudget::control_bytes().expect("test root layout");
    let budget = ByteBudget::try_new(
        root158
            .checked_add(16 * 1024 * 1024)
            .expect("test quota total"),
    )
    .expect("test budget admission");
    let directory = tempfile::tempdir()?;
    // Both independently generated and provider-generated material exercise the real import paths.
    openssl(
        directory.path(),
        &[
            "genpkey",
            "-algorithm",
            "RSA",
            "-pkeyopt",
            "rsa_keygen_bits:2048",
            "-out",
            "peer.pem",
        ],
    )?;
    openssl(
        directory.path(),
        &[
            "genpkey",
            "-algorithm",
            "RSA",
            "-pkeyopt",
            "rsa_keygen_bits:2056",
            "-out",
            "peer2056.pem",
        ],
    )?;
    let peer2056_pem = Zeroizing::new(fs::read(directory.path().join("peer2056.pem"))?);
    let peer2056 = PrivateKey::from_pem(&peer2056_pem, DecodeScope::new(&budget))?;
    assert_eq!(peer2056.bit_length(), 2056);
    let peer_pem = Zeroizing::new(fs::read(directory.path().join("peer.pem"))?);
    let peer = PrivateKey::from_pem(&peer_pem, DecodeScope::new(&budget))?;
    for bits in [1024, 1536] {
        openssl(
            directory.path(),
            &[
                "genpkey",
                "-algorithm",
                "RSA",
                "-pkeyopt",
                &format!("rsa_keygen_bits:{bits}"),
                "-out",
                "weak.pem",
            ],
        )?;
        let pem = Zeroizing::new(fs::read(directory.path().join("weak.pem"))?);
        assert_eq!(
            PrivateKey::from_pem(&pem, DecodeScope::new(&budget))
                .err()
                .map(|error| error.status()),
            Some(StatusCode::BadCertificateInvalid)
        );
        openssl(
            directory.path(),
            &[
                "pkey", "-in", "weak.pem", "-pubout", "-outform", "DER", "-out", "weak.der",
            ],
        )?;
        let spki = fs::read(directory.path().join("weak.der"))?;
        assert_eq!(
            PublicKey::from_spki(&spki, DecodeScope::new(&budget))
                .err()
                .map(|error| error.status()),
            Some(StatusCode::BadCertificateInvalid)
        );
    }
    for (label, key) in [
        (
            "aws-modern-2048",
            PrivateKey::generate(2048, DecodeScope::new(&budget))?,
        ),
        ("openssl-2048", peer),
        ("openssl-2056-import", peer2056),
    ] {
        let temporary = DecodeScope::new(&budget);
        let pem = pem_key(&key, &temporary)?;
        fs::write(directory.path().join("key.pem"), &pem)?;
        let native_public = key.material.decrypting.public_key();
        let public: aws_lc_rs::encoding::PublicKeyX509Der<'static> =
            native_public.as_der().map_err(|_| "SPKI export failed")?;
        fs::write(directory.path().join("public.der"), public.as_ref())?;
        openssl(
            directory.path(),
            &[
                "pkey",
                "-pubin",
                "-inform",
                "DER",
                "-in",
                "public.der",
                "-out",
                "public.pem",
            ],
        )?;
        let public = PublicKey::from_spki(public.as_ref(), DecodeScope::new(&budget))?;
        let message = b"OPC UA independent RSA vector\0exact target";
        fs::write(directory.path().join("message.bin"), message)?;
        for (algorithm, padding, digest) in [
            (RsaEncryptionAlgorithm::Pkcs1v15, "pkcs1", "sha1"),
            (RsaEncryptionAlgorithm::OaepSha1, "oaep", "sha1"),
            (RsaEncryptionAlgorithm::OaepSha256, "oaep", "sha256"),
        ] {
            let mut cipher = vec![0; key.size()];
            assert_eq!(public.encrypt(algorithm, message, &mut cipher)?, key.size());
            fs::write(directory.path().join("cipher.bin"), &cipher)?;
            let padding = format!("rsa_padding_mode:{padding}");
            let digest = format!("rsa_oaep_md:{digest}");
            let mgf = digest.replace("oaep_md", "mgf1_md");
            let mut decrypt = vec![
                "pkeyutl",
                "-decrypt",
                "-inkey",
                "key.pem",
                "-in",
                "cipher.bin",
                "-out",
                "plain.bin",
                "-pkeyopt",
                &padding,
            ];
            if !padding.ends_with("pkcs1") {
                decrypt.extend(["-pkeyopt", &digest, "-pkeyopt", &mgf]);
            }
            openssl(directory.path(), &decrypt)?;
            assert_eq!(fs::read(directory.path().join("plain.bin"))?, message);
            let mut encrypt = vec![
                "pkeyutl",
                "-encrypt",
                "-pubin",
                "-inkey",
                "public.pem",
                "-in",
                "message.bin",
                "-out",
                "cipher.bin",
                "-pkeyopt",
                &padding,
            ];
            if !padding.ends_with("pkcs1") {
                encrypt.extend(["-pkeyopt", &digest, "-pkeyopt", &mgf]);
            }
            openssl(directory.path(), &encrypt)?;
            let cipher = fs::read(directory.path().join("cipher.bin"))?;
            let mut plain = Zeroizing::new(vec![0; message.len()]);
            assert_eq!(key.decrypt(algorithm, &cipher, &mut plain)?, message.len());
            assert_eq!(plain.as_slice(), message);
            assert!(key
                .decrypt(algorithm, &cipher[..cipher.len() - 1], &mut plain)
                .is_err());
            println!("{label}: bidirectional {algorithm:?} PASS");
        }
        openssl(
            directory.path(),
            &[
                "dgst",
                "-sha1",
                "-sign",
                "key.pem",
                "-out",
                "signature.bin",
                "message.bin",
            ],
        )?;
        let sha1 = fs::read(directory.path().join("signature.bin"))?;
        assert!(!public.verify(RsaSignatureAlgorithm::Pkcs1Sha1, message, &sha1));
        for (algorithm, pss) in [
            (RsaSignatureAlgorithm::Pkcs1Sha256, false),
            (RsaSignatureAlgorithm::PssSha256, true),
        ] {
            let mut signature = vec![0; key.size()];
            key.sign(algorithm, message, &mut signature)?;
            fs::write(directory.path().join("signature.bin"), &signature)?;
            let mut verify = vec![
                "dgst",
                "-sha256",
                "-verify",
                "public.pem",
                "-signature",
                "signature.bin",
            ];
            if pss {
                verify.extend([
                    "-sigopt",
                    "rsa_padding_mode:pss",
                    "-sigopt",
                    "rsa_pss_saltlen:32",
                ]);
            }
            verify.push("message.bin");
            openssl(directory.path(), &verify)?;
            let mut sign = vec![
                "dgst",
                "-sha256",
                "-sign",
                "key.pem",
                "-out",
                "signature.bin",
            ];
            if pss {
                sign.extend([
                    "-sigopt",
                    "rsa_padding_mode:pss",
                    "-sigopt",
                    "rsa_pss_saltlen:32",
                ]);
            }
            sign.push("message.bin");
            openssl(directory.path(), &sign)?;
            let signature = fs::read(directory.path().join("signature.bin"))?;
            assert!(public.verify(algorithm, message, &signature));
            assert!(!public.verify(algorithm, b"changed message", &signature));
            assert!(!public.verify(algorithm, message, &signature[..signature.len() - 1]));
            println!("{label}: bidirectional {algorithm:?} PASS");
        }
        let mut data = crate::X509Data::sample_cert();
        data.key_size = key.bit_length() as u32;
        data.common_name = "Literal, CN=not-an-injected-attribute".into();
        let cert = crate::X509::from_pkey(&key, &data)?;
        fs::write(directory.path().join("certificate.der"), cert.as_der())?;
        openssl(
            directory.path(),
            &[
                "x509",
                "-inform",
                "DER",
                "-in",
                "certificate.der",
                "-out",
                "certificate.pem",
            ],
        )?;
        openssl(
            directory.path(),
            &[
                "verify",
                "-check_ss_sig",
                "-CAfile",
                "certificate.pem",
                "certificate.pem",
            ],
        )?;
        println!("{label}: independent self-signed certificate PASS");
    }
    Ok(())
}

#[test]
fn rsa_key_generation_and_import_enforce_strength_limits() -> Result<(), Box<dyn StdError>> {
    let root159 = ByteBudget::control_bytes().expect("test root layout");
    let budget = ByteBudget::try_new(root159.checked_add(1024 * 1024).expect("test quota total"))
        .expect("test budget admission");
    for bits in [2048, 3072, 4096] {
        let key = PrivateKey::generate(bits, DecodeScope::new(&budget))?;
        assert_eq!(key.bit_length(), bits as usize);
        let temporary = DecodeScope::new(&budget);
        let pem = pem_key(&key, &temporary)?;
        let imported = PrivateKey::from_pem(&pem, DecodeScope::new(&budget))?;
        assert_eq!(imported.public_key_der(), key.public_key_der());
        let mut signature = vec![0; key.size()];
        assert_eq!(
            imported.sign(
                RsaSignatureAlgorithm::Pkcs1Sha256,
                b"strength",
                &mut signature
            )?,
            (bits as usize).div_ceil(8)
        );
    }
    for bits in [2056, 2176, 4097, 8192] {
        assert_eq!(
            PrivateKey::generate(bits, DecodeScope::new(&budget))
                .err()
                .map(|e| e.status()),
            Some(StatusCode::BadNotSupported)
        );
    }
    assert!(validate_public_parts(&[0x80; 513], &[1, 0, 1]).is_err());
    assert!(validate_public_parts(&[0x7f; 256], &[1, 0, 1]).is_err());
    assert!(validate_public_parts(&[0x80; 256], &[2, 0, 0, 0, 0]).is_err());
    assert!(validate_public_parts(&[0x80; 256], &[0]).is_err());
    Ok(())
}

fn latency_profile(
    policy: crate::SecurityPolicy,
    bits: u32,
    payload: usize,
    operation: &str,
    mut action: impl FnMut() -> EncodingResult<usize>,
) -> EncodingResult<()> {
    for _ in 0..32 {
        std::hint::black_box(action()?);
    }
    let mut samples = Vec::with_capacity(384);
    for _ in 0..384 {
        let begin = std::time::Instant::now();
        let output = action()?;
        let elapsed = begin.elapsed().as_nanos();
        std::hint::black_box(output);
        samples.push(elapsed);
    }
    samples.sort_unstable();
    println!("RSA_LATENCY policy={policy:?} bits={bits} payload={payload} concurrency=1 operation={operation} samples={} p50_ns={} p95_ns={} p99_ns={}", samples.len(), samples[samples.len() / 2], samples[samples.len() * 95 / 100], samples[samples.len() * 99 / 100]);
    Ok(())
}

#[test]
#[ignore = "Runs isolated RSA latency measurements; use the source-bound qualification runner"]
fn rsa_current_provider_latency_profile() -> EncodingResult<()> {
    let root160 = ByteBudget::control_bytes().expect("test root layout");
    let budget = ByteBudget::try_new(
        root160
            .checked_add(16 * 1024 * 1024)
            .expect("test quota total"),
    )
    .expect("test budget admission");
    for (policy, bits) in [
        (crate::SecurityPolicy::Basic256Sha256, 2048),
        (crate::SecurityPolicy::Aes128Sha256RsaOaep, 2048),
        (crate::SecurityPolicy::Aes256Sha256RsaPss, 4096),
    ] {
        let (cert, key) = crate::X509::cert_and_pkey(
            &crate::X509Data {
                key_size: bits,
                common_name: "RSA performance fixture".into(),
                organization: "ng-gateway".into(),
                organizational_unit: "tests".into(),
                country: "IE".into(),
                state: "Dublin".into(),
                alt_host_names: Vec::<String>::new().into(),
                certificate_duration_days: 1,
            },
            DecodeScope::new(&budget),
        )
        .map_err(|_| invalid_key())?;
        let public = cert.public_key(DecodeScope::new(&budget))?;
        for length in [32, 1024] {
            let message = vec![0x5a; length];
            let mut cipher = vec![0; policy.calculate_cipher_text_size(length, &public)?];
            let mut plain = Zeroizing::new(vec![0; length]);
            let mut signature = vec![0; key.size()];
            let produced = policy.asymmetric_encrypt(&public, &message, &mut cipher)?;
            assert_eq!(produced, cipher.len());
            assert_eq!(
                policy.asymmetric_decrypt(&key, &cipher, &mut plain)?,
                length
            );
            assert_eq!(plain.as_slice(), message);
            policy.asymmetric_sign(&key, &message, &mut signature)?;
            policy.asymmetric_verify_signature(&public, &message, &signature)?;
            latency_profile(policy, bits, length, "encrypt", || {
                policy.asymmetric_encrypt(&public, &message, &mut cipher)
            })?;
            latency_profile(policy, bits, length, "decrypt", || {
                policy.asymmetric_decrypt(&key, &cipher, &mut plain)
            })?;
            latency_profile(policy, bits, length, "sign", || {
                policy.asymmetric_sign(&key, &message, &mut signature)
            })?;
            latency_profile(policy, bits, length, "verify", || {
                policy.asymmetric_verify_signature(&public, &message, &signature)?;
                Ok(signature.len())
            })?;
        }
    }
    Ok(())
}
