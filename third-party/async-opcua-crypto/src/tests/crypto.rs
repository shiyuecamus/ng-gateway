use crate::rsa_key::RsaSignatureAlgorithm;
use crate::tests::fixture_scope;
use der::{
    asn1::{BitString, UintRef},
    Decode, Encode,
};
use ng_gateway_runtime::admission::ByteBudget;
use opcua_types::admission::DecodeScope;
use std::fs::File;
use std::io::Write;

use opcua_types::{SignatureData, StatusCode, UAString};

use crate::rsa_key::{PrivateKey, PublicKey};
use crate::{
    certificate_store::*,
    from_hex, hash,
    policy::aes::{
        Aes128Sha256RsaOaep, AesAsymmetricEncryptionAlgorithm, AesSecurityPolicy, OaepSha1,
        OaepSha256, Pkcs1v15,
    },
    random,
    tests::{make_certificate_store, make_test_cert_2048, APPLICATION_HOSTNAME, APPLICATION_URI},
    user_identity::{legacy_secret_decrypt, legacy_secret_encrypt},
    x509::{X509Data, X509},
    SecurityPolicy, SHA1_SIZE, SHA256_SIZE,
};

#[test]
fn create_cert() {
    let (x509, _) = make_test_cert_2048();
    let not_before = x509.not_before().unwrap().to_string();
    println!("Not before = {not_before}");
    let not_after = x509.not_after().unwrap().to_string();
    println!("Not after = {not_after}");
}

#[test]
fn ensure_pki_path() {
    let (tmp_dir, cert_store) = make_certificate_store();
    let pki = cert_store.pki_path.clone();
    for dirname in ["rejected", "trusted"].iter() {
        let mut subdir = pki.to_path_buf();
        subdir.push(dirname);
        assert!(subdir.exists());
    }
    drop(tmp_dir);
}

#[test]
fn create_own_cert_in_pki() {
    let args = X509Data {
        key_size: 2048,
        common_name: "x".to_string(),
        organization: "x.org".to_string(),
        organizational_unit: "x.org ops".to_string(),
        country: "EN".to_string(),
        state: "London".to_string(),
        alt_host_names: vec!["host1".to_string(), "host2".to_string()].into(),
        certificate_duration_days: 60,
    };

    let (tmp_dir, cert_store) = make_certificate_store();
    let result = cert_store.create_and_store_application_instance_cert(&args, false);
    assert!(result.is_ok());

    // Create again with no overwrite
    let result = cert_store.create_and_store_application_instance_cert(&args, false);
    assert!(result.is_err());

    // Create again with overwrite
    let result = cert_store.create_and_store_application_instance_cert(&args, true);
    assert!(result.is_ok());
    drop(tmp_dir)
}

#[test]
fn create_rejected_cert_in_pki() {
    let (tmp_dir, cert_store) = make_certificate_store();

    let (cert, _) = make_test_cert_2048();
    let result = cert_store.store_rejected_cert(&cert);
    assert!(result.is_ok());

    let path = result.unwrap();
    assert!(path.exists());
    drop(tmp_dir);
}

#[test]
fn test_and_reject_application_instance_cert() {
    let _fixture_cpu = crate::tests::CERTIFICATE_VALIDATION_TEST_CPU
        .lock()
        .expect("certificate validation fixture scheduling lock");
    let (tmp_dir, cert_store) = make_certificate_store();

    // Make an unrecognized cert
    let (cert, _) = make_test_cert_2048();
    let result = cert_store.validate_application_instance_cert(
        &cert,
        SecurityPolicy::Basic256Sha256,
        None,
        None,
    );
    assert!(result.is_err());

    drop(tmp_dir);
}

#[test]
fn test_and_trust_application_instance_cert() {
    let _fixture_cpu = crate::tests::CERTIFICATE_VALIDATION_TEST_CPU
        .lock()
        .expect("certificate validation fixture scheduling lock");
    let (tmp_dir, cert_store) = make_certificate_store();

    // Make a cert, write it to the trusted dir
    let (cert, _) = make_test_cert_2048();

    // Simulate user/admin copying cert to the trusted folder
    let der = cert.as_der().to_vec();
    let mut cert_trusted_path = cert_store.trusted_certs_dir();
    cert_trusted_path.push(
        CertificateStore::cert_file_name(&cert)
            .expect("certificate filename")
            .as_str(),
    );
    {
        println!("Writing der file to {cert_trusted_path:?}");
        let mut file = File::create(cert_trusted_path).unwrap();
        assert!(file.write(&der).is_ok());
    }

    // Now validate the cert was stored properly
    let result = cert_store.validate_application_instance_cert(
        &cert,
        SecurityPolicy::Basic256Sha256,
        None,
        None,
    );
    assert!(result.is_ok());

    drop(tmp_dir);
}

#[test]
fn test_and_reject_thumbprint_mismatch() {
    let _fixture_cpu = crate::tests::CERTIFICATE_VALIDATION_TEST_CPU
        .lock()
        .expect("certificate validation fixture scheduling lock");
    let (tmp_dir, cert_store) = make_certificate_store();

    // Make two certs, write it to the trusted dir
    let (cert, _) = make_test_cert_2048();
    let (cert2, _) = make_test_cert_2048();

    // Simulate user/admin copying cert to the trusted folder and renaming it to cert2's name,
    // e.g. to trick the cert store to trust an untrusted cert
    let der = cert.as_der().to_vec();
    let mut cert_trusted_path = cert_store.trusted_certs_dir();
    cert_trusted_path.push(
        CertificateStore::cert_file_name(&cert2)
            .expect("certificate filename")
            .as_str(),
    );
    {
        let mut file = File::create(cert_trusted_path).unwrap();
        assert!(file.write(&der).is_ok());
    }

    // Now validate the cert was rejected because the thumbprint does not match the one on disk
    let result = cert_store.validate_application_instance_cert(
        &cert2,
        SecurityPolicy::Basic256Sha256,
        None,
        None,
    );
    assert!(result.is_err());

    drop(tmp_dir);
}

fn test_asymmetric_encrypt_and_decrypt(
    cert: &X509,
    key: &PrivateKey,
    security_policy: SecurityPolicy,
    plaintext_size: usize,
) {
    let plaintext = (0..plaintext_size)
        .map(|i| (i % 256) as u8)
        .collect::<Vec<u8>>();

    let mut ciphertext = vec![0u8; plaintext_size + 8192];
    let mut plaintext2 = vec![0u8; plaintext_size + 8192];

    println!("Encrypt with security policy {security_policy:?}");
    println!("Encrypting data of length {plaintext_size}");
    let encrypted_size = security_policy
        .asymmetric_encrypt(
            &cert.public_key(fixture_scope()).unwrap(),
            &plaintext,
            &mut ciphertext,
        )
        .unwrap();
    println!("Encrypted size = {encrypted_size}");
    println!("Decrypting cipher text back");
    let decrypted_size = security_policy
        .asymmetric_decrypt(key, &ciphertext[..encrypted_size], &mut plaintext2)
        .unwrap();
    println!("Decrypted size = {decrypted_size}");

    assert_eq!(plaintext_size, decrypted_size);
    assert_eq!(&plaintext[..], &plaintext2[..decrypted_size]);
}

#[test]
fn native_rsa_decrypt_rejects_partial_ciphertext_block() -> Result<(), opcua_types::Error> {
    let (cert, key) = make_test_cert_2048();
    let public = cert.public_key(fixture_scope())?;
    for policy in [
        SecurityPolicy::Aes128Sha256RsaOaep,
        SecurityPolicy::Basic256Sha256,
        SecurityPolicy::Aes256Sha256RsaPss,
    ] {
        let mut wire = vec![0; key.size()];
        let size = policy.asymmetric_encrypt(&public, &[0x5a; 16], &mut wire)?;
        let mut output = vec![0; size];
        assert_eq!(
            policy
                .asymmetric_decrypt(&key, &wire[..size - 1], &mut output)
                .err()
                .map(|e| e.status()),
            Some(StatusCode::BadSecurityChecksFailed),
            "Partial RSA block must be a typed input error: {policy:?}"
        );
    }
    Ok(())
}

#[test]
fn native_rsa_destination_bounds_are_checked_and_exact_plaintext_fits(
) -> Result<(), opcua_types::Error> {
    let (cert, key) = make_test_cert_2048();
    let public = cert.public_key(fixture_scope())?;
    for policy in [
        SecurityPolicy::Aes128Sha256RsaOaep,
        SecurityPolicy::Basic256Sha256,
        SecurityPolicy::Aes256Sha256RsaPss,
    ] {
        let mut wire = vec![0; key.size()];
        let size = policy.asymmetric_encrypt(&public, &[0x5a; 16], &mut wire)?;
        let mut exact = [0; 16];
        assert_eq!(
            policy.asymmetric_decrypt(&key, &wire[..size], &mut exact)?,
            exact.len()
        );
        assert_eq!(exact, [0x5a; 16]);
        let mut short = [0; 15];
        assert_eq!(
            policy
                .asymmetric_decrypt(&key, &wire[..size], &mut short)
                .err()
                .map(|e| e.status()),
            Some(StatusCode::BadSecurityChecksFailed)
        );
        assert!(policy
            .asymmetric_encrypt(&public, &[0x5a; 16], &mut wire[..size - 1])
            .is_err());
    }
    Ok(())
}

#[test]
fn asymmetric_encrypt_and_decrypt() {
    let (cert, key) = make_test_cert_2048();
    // Try all security policies, ensure they encrypt / decrypt for various sizes
    for security_policy in &[
        SecurityPolicy::Basic256Sha256,
        SecurityPolicy::Aes128Sha256RsaOaep,
        SecurityPolicy::Aes256Sha256RsaPss,
    ] {
        for data_size in &[0, 1, 127, 128, 129, 255, 256, 257, 13001] {
            test_asymmetric_encrypt_and_decrypt(&cert, &key, *security_policy, *data_size);
        }
    }
}

#[test]
fn test_calculate_cipher_text_size() {
    let (_, pkey) = make_test_cert_2048();
    let s = pkey.size();

    // Testing -11 bounds
    assert_eq!(
        Pkcs1v15::ALGORITHM
            .ciphertext_size(s, 1)
            .expect("valid RSA layout"),
        256
    );
    assert_eq!(
        Pkcs1v15::ALGORITHM
            .ciphertext_size(s, 245)
            .expect("valid RSA layout"),
        256
    );
    assert_eq!(
        Pkcs1v15::ALGORITHM
            .ciphertext_size(s, 246)
            .expect("valid RSA layout"),
        512
    );
    assert_eq!(
        Pkcs1v15::ALGORITHM
            .ciphertext_size(s, 255)
            .expect("valid RSA layout"),
        512
    );
    assert_eq!(
        Pkcs1v15::ALGORITHM
            .ciphertext_size(s, 256)
            .expect("valid RSA layout"),
        512
    );
    assert_eq!(
        Pkcs1v15::ALGORITHM
            .ciphertext_size(s, 512)
            .expect("valid RSA layout"),
        768
    );

    // Testing -42 bounds
    assert_eq!(
        OaepSha1::ALGORITHM
            .ciphertext_size(s, 1)
            .expect("valid RSA layout"),
        256
    );
    assert_eq!(
        OaepSha1::ALGORITHM
            .ciphertext_size(s, 214)
            .expect("valid RSA layout"),
        256
    );
    assert_eq!(
        OaepSha1::ALGORITHM
            .ciphertext_size(s, 215)
            .expect("valid RSA layout"),
        512
    );
    assert_eq!(
        OaepSha1::ALGORITHM
            .ciphertext_size(s, 255)
            .expect("valid RSA layout"),
        512
    );
    assert_eq!(
        OaepSha1::ALGORITHM
            .ciphertext_size(s, 256)
            .expect("valid RSA layout"),
        512
    );
    assert_eq!(
        OaepSha1::ALGORITHM
            .ciphertext_size(s, 512)
            .expect("valid RSA layout"),
        768
    );

    // Testing -66 bounds
    assert_eq!(
        OaepSha256::ALGORITHM
            .ciphertext_size(s, 1)
            .expect("valid RSA layout"),
        256
    );
    assert_eq!(
        OaepSha256::ALGORITHM
            .ciphertext_size(s, 190)
            .expect("valid RSA layout"),
        256
    );
    assert_eq!(
        OaepSha256::ALGORITHM
            .ciphertext_size(s, 191)
            .expect("valid RSA layout"),
        512
    );
    assert_eq!(
        OaepSha256::ALGORITHM
            .ciphertext_size(s, 255)
            .expect("valid RSA layout"),
        512
    );
    assert_eq!(
        OaepSha256::ALGORITHM
            .ciphertext_size(s, 256)
            .expect("valid RSA layout"),
        512
    );
    assert_eq!(
        OaepSha256::ALGORITHM
            .ciphertext_size(s, 512)
            .expect("valid RSA layout"),
        768
    );
}

#[test]
fn calculate_cipher_text_size2() {
    let (cert, private_key) = make_test_cert_2048();
    let public_key = cert.public_key(fixture_scope()).unwrap();

    fn inner_test<T: AesAsymmetricEncryptionAlgorithm>(
        private_key: &PrivateKey,
        public_key: &PublicKey,
    ) {
        // The cipher text size function should report exactly the same value as the value returned
        // by encrypting bytes. This is especially important on boundary values.
        for src_len in 1..550 {
            let src = vec![127u8; src_len];

            // Encrypt the bytes to a dst buffer of the expected size with padding
            let expected_size = T::ALGORITHM
                .ciphertext_size(private_key.size(), src_len)
                .expect("valid RSA layout");
            let mut dst = vec![0u8; expected_size];
            let actual_size = public_key.encrypt(T::ALGORITHM, &src, &mut dst).unwrap();
            if expected_size != actual_size {
                println!(
                    "Expected size {expected_size} != actual size {actual_size} for src length {src_len}"
                );
                assert_eq!(expected_size, actual_size);
            }

            // Decrypt to be sure the data is same as input
            let mut src2 = vec![0u8; expected_size];
            let src2_len = private_key.decrypt(T::ALGORITHM, &dst, &mut src2).unwrap();
            assert_eq!(src_len, src2_len);
            assert_eq!(&src[..], &src2[..src2_len]);
        }
    }

    inner_test::<Pkcs1v15>(&private_key, &public_key);
    inner_test::<OaepSha1>(&private_key, &public_key);
    inner_test::<OaepSha256>(&private_key, &public_key);
}

#[test]
fn retired_policies_reject_asymmetric_operations() -> Result<(), opcua_types::Error> {
    let (cert, private_key) = make_test_cert_2048();
    let public_key = cert.public_key(fixture_scope())?;
    let mut output = vec![0xa5; private_key.size()];
    let data = b"policy rejection";
    for policy in [
        SecurityPolicy::Basic128Rsa15,
        SecurityPolicy::Basic256,
        SecurityPolicy::Unknown,
    ] {
        let rejected = StatusCode::BadSecurityPolicyRejected;
        assert_eq!(
            policy
                .asymmetric_sign(&private_key, data, &mut output)
                .unwrap_err()
                .status(),
            rejected
        );
        assert_eq!(
            policy
                .asymmetric_verify_signature(&public_key, data, &output)
                .unwrap_err()
                .status(),
            rejected
        );
        assert_eq!(
            policy
                .asymmetric_encrypt(&public_key, data, &mut output)
                .unwrap_err()
                .status(),
            rejected
        );
        assert_eq!(
            policy
                .asymmetric_decrypt(&private_key, data, &mut output)
                .unwrap_err()
                .status(),
            rejected
        );
        assert!(output.iter().all(|byte| *byte == 0xa5));
    }
    Ok(())
}

#[test]
fn sign_verify_sha256() {
    let (cert, private_key) = make_test_cert_2048();

    let msg = b"Mary had a little lamb";
    let msg2 = b"It's fleece was white as snow";
    let mut signature = [0u8; 256];
    let signed_len = private_key
        .sign(RsaSignatureAlgorithm::Pkcs1Sha256, msg, &mut signature)
        .unwrap();

    assert_eq!(signed_len, 256);
    let public_key = cert.public_key(fixture_scope()).unwrap();

    assert!(public_key.verify(RsaSignatureAlgorithm::Pkcs1Sha256, msg, &signature));
    assert!(!public_key.verify(RsaSignatureAlgorithm::Pkcs1Sha256, msg2, &signature));

    assert!(!public_key.verify(
        RsaSignatureAlgorithm::Pkcs1Sha256,
        msg,
        &signature[..signature.len() - 1]
    ));
    signature[0] = !signature[0]; // bitwise not
    assert!(!public_key.verify(RsaSignatureAlgorithm::Pkcs1Sha256, msg, &signature));
}

#[test]
fn sign_verify_sha256_pss() {
    let (cert, private_key) = make_test_cert_2048();

    let msg = b"Mary had a little lamb";
    let msg2 = b"It's fleece was white as snow";
    let mut signature = [0u8; 256];
    let signed_len = private_key
        .sign(RsaSignatureAlgorithm::PssSha256, msg, &mut signature)
        .unwrap();

    assert_eq!(signed_len, 256);
    let public_key = cert.public_key(fixture_scope()).unwrap();

    assert!(public_key.verify(RsaSignatureAlgorithm::PssSha256, msg, &signature));
    assert!(!public_key.verify(RsaSignatureAlgorithm::PssSha256, msg2, &signature));

    assert!(!public_key.verify(
        RsaSignatureAlgorithm::PssSha256,
        msg,
        &signature[..signature.len() - 1]
    ));
    signature[0] = !signature[0]; // bitwise not
    assert!(!public_key.verify(RsaSignatureAlgorithm::PssSha256, msg, &signature));
}

#[test]
fn sign_hmac_sha1() {
    use crate::hash;

    let key = b"key";
    let data = b"";

    let mut signature_wrong_size = [0u8; SHA1_SIZE - 1];
    assert!(hash::hmac_sha1(key, data, &mut signature_wrong_size).is_err());

    let mut signature = [0u8; SHA1_SIZE];
    assert!(hash::hmac_sha1(key, data, &mut signature).is_ok());
    let expected = from_hex("f42bb0eeb018ebbd4597ae7213711ec60760843f");
    assert_eq!(&signature, &expected[..]);

    let data = b"The quick brown fox jumps over the lazy dog";
    assert!(hash::hmac_sha1(key, data, &mut signature).is_ok());
    let expected = from_hex("de7c9b85b8b78aa6bc8a7a36f70a90701c9db4d9");
    assert_eq!(&signature, &expected[..]);

    assert!(hash::verify_hmac_sha1(key, data, &expected));
    assert!(!hash::verify_hmac_sha1(key, &data[1..], &expected));
}

#[test]
fn sign_hmac_sha256() {
    let key = b"key";
    let data = b"";

    let mut signature_wrong_size = [0u8; SHA256_SIZE - 1];
    assert!(hash::hmac_sha256(key, data, &mut signature_wrong_size).is_err());

    let mut signature = [0u8; SHA256_SIZE];

    assert!(hash::hmac_sha256(key, data, &mut signature).is_ok());

    let expected = from_hex("5d5d139563c95b5967b9bd9a8c9b233a9dedb45072794cd232dc1b74832607d0");
    assert_eq!(&signature, &expected[..]);

    let data = b"The quick brown fox jumps over the lazy dog";
    assert!(hash::hmac_sha256(key, data, &mut signature).is_ok());
    let expected = from_hex("f7bc83f430538424b13298e6aa6fb143ef4d59a14946175997479dbc2d1a3cd8");
    assert_eq!(&signature, &expected[..]);

    assert!(hash::verify_hmac_sha256(key, data, &expected));
    assert!(!hash::verify_hmac_sha1(key, &data[1..], &expected));
}

#[test]
fn generate_nonce() {
    // Generate a random nonce through the function and ensure it is the expected length
    assert!(SecurityPolicy::None.random_nonce().is_null());
    for policy in [
        SecurityPolicy::Basic256Sha256,
        SecurityPolicy::Aes128Sha256RsaOaep,
        SecurityPolicy::Aes256Sha256RsaPss,
    ] {
        assert_eq!(policy.random_nonce().as_ref().len(), 32);
    }
}

#[test]
fn certificate_with_hostname_mismatch() {
    let (cert, _) = make_test_cert_2048();
    let wrong_host_name = format!("wrong_{APPLICATION_HOSTNAME}");

    // Create a certificate and ensure that when the hostname does not match, the verification fails
    // with the correct error
    let result = cert.validate_hostname(&wrong_host_name).unwrap_err();
    assert_eq!(result.status(), StatusCode::BadCertificateHostNameInvalid);

    // Create a certificate and ensure that when the hostname does  match, the verification succeeds
    cert.validate_hostname(APPLICATION_HOSTNAME).unwrap();

    // Try a few times with different case
    cert.validate_hostname(&APPLICATION_HOSTNAME.to_string().to_uppercase())
        .unwrap();
    cert.validate_hostname(&APPLICATION_HOSTNAME.to_string().to_lowercase())
        .unwrap();
}

#[test]
fn certificate_with_application_uri_mismatch() {
    let (cert, _) = make_test_cert_2048();

    // Compare the certificate to the wrong application uri in the description, expect error
    let result = cert.validate_application_uri("urn:WrongURI").unwrap_err();
    assert_eq!(result.status(), StatusCode::BadCertificateUriInvalid);

    // Compare the certificate to the correct application uri in the description, expect success
    cert.validate_application_uri(APPLICATION_URI).unwrap();
}

#[test]
fn encrypt_decrypt_password() {
    let password = String::from("abcdef123456");
    let nonce = random::byte_string(20);

    let (cert, pkey) = make_test_cert_2048();

    let scope = fixture_scope();
    let secret = legacy_secret_encrypt(
        password.as_bytes(),
        nonce.as_ref(),
        &cert,
        SecurityPolicy::Aes128Sha256RsaOaep,
        &scope,
    )
    .unwrap();
    let password2 = legacy_secret_decrypt::<
        <Aes128Sha256RsaOaep as AesSecurityPolicy>::AsymmetricEncryption,
    >(&secret, nonce.as_ref(), &pkey, fixture_scope())
    .unwrap();

    assert_eq!(password, std::str::from_utf8(password2.as_slice()).unwrap());
}

/// A rich diagnostic must preserve the original inclusive validity policy.
#[test]
fn certificate_validity_errors_preserve_protocol_status() -> Result<(), Box<dyn std::error::Error>>
{
    let (cert, _) = make_test_cert_2048();
    let first = cert.not_before()?;
    let last = cert.not_after()?;
    cert.validate_time(&first)?;
    cert.validate_time(&last)?;
    assert_eq!(
        cert.validate_time(&(first - chrono::Duration::seconds(1)))
            .expect_err("future certificate must fail")
            .status(),
        StatusCode::BadCertificateTimeInvalid
    );
    assert_eq!(
        cert.validate_time(&(last + chrono::Duration::seconds(1)))
            .expect_err("expired certificate must fail")
            .status(),
        StatusCode::BadCertificateTimeInvalid
    );
    let error = cert
        .validate_application_uri("urn:peer-sensitive-sentinel")
        .expect_err("different application must fail");
    assert_eq!(error.status(), StatusCode::BadCertificateUriInvalid);
    assert!(!error.to_string().contains("peer-sensitive-sentinel"));
    Ok(())
}

/// A failed trust publication cannot be mistaken for a successfully stored identity.
#[test]
fn trusted_certificate_persistence_failure_is_explicit() -> Result<(), Box<dyn std::error::Error>> {
    let _fixture_cpu = crate::tests::CERTIFICATE_VALIDATION_TEST_CPU
        .lock()
        .expect("certificate validation fixture scheduling lock");
    let (_dir, mut store) = make_certificate_store();
    let (cert, _) = make_test_cert_2048();
    store.set_trust_unknown_certs(true);
    std::fs::remove_dir(store.trusted_certs_dir())?;
    std::fs::write(store.trusted_certs_dir(), b"blocked-directory")?;
    let error = store
        .validate_application_instance_cert(&cert, SecurityPolicy::Basic256Sha256, None, None)
        .expect_err("trust persistence failure must deny validation");
    assert_eq!(error.status(), StatusCode::BadUnexpectedError);
    assert!(error
        .to_string()
        .contains("Cannot persist newly trusted certificate"));
    Ok(())
}

/// Failure to retain an untrusted peer for review never changes the rejection status.
#[test]
fn rejected_certificate_persistence_failure_preserves_denial(
) -> Result<(), Box<dyn std::error::Error>> {
    let _fixture_cpu = crate::tests::CERTIFICATE_VALIDATION_TEST_CPU
        .lock()
        .expect("certificate validation fixture scheduling lock");
    let (_dir, store) = make_certificate_store();
    let (cert, _) = make_test_cert_2048();
    std::fs::remove_dir(store.rejected_certs_dir())?;
    std::fs::write(store.rejected_certs_dir(), b"blocked-directory")?;
    let error = store
        .validate_application_instance_cert(&cert, SecurityPolicy::Basic256Sha256, None, None)
        .expect_err("unknown peer must remain untrusted");
    assert_eq!(error.status(), StatusCode::BadCertificateUntrusted);
    assert!(error.to_string().contains("rejected persistence failed"));
    Ok(())
}

#[test]
fn skip_optional_certificate_checks_cannot_enable_retired_policies(
) -> Result<(), Box<dyn std::error::Error>> {
    let _fixture_cpu = crate::tests::CERTIFICATE_VALIDATION_TEST_CPU
        .lock()
        .expect("certificate validation fixture scheduling lock");
    let (_dir, mut store) = make_certificate_store();
    let (cert, _) = make_test_cert_2048();
    store.set_trust_unknown_certs(true);
    store.set_skip_verify_certs(true);
    // A short modulus must fail before the verification override or the fixture's signature.
    let mut weak = x509_cert::Certificate::from_der(cert.as_der())?;
    let public = pkcs1::RsaPublicKey {
        modulus: UintRef::new(&[0x81; 128])?,
        public_exponent: UintRef::new(&[1, 0, 1])?,
    };
    weak.tbs_certificate
        .subject_public_key_info
        .subject_public_key = BitString::from_bytes(&public.to_der()?)?;
    let weak = X509::from_der(&weak.to_der()?, fixture_scope())?;
    assert_eq!(weak.key_length()?, 1024);
    assert_eq!(
        weak.public_key(fixture_scope()).unwrap_err().status(),
        StatusCode::BadCertificateInvalid
    );
    let error = store
        .validate_application_instance_cert(&weak, SecurityPolicy::Basic256Sha256, None, None)
        .expect_err("short keys must fail even if optional checks are skipped");
    assert_eq!(error.status(), StatusCode::BadSecurityChecksFailed);
    assert!(error.to_string().contains("key length"));
    for policy in [SecurityPolicy::Basic128Rsa15, SecurityPolicy::Basic256] {
        let error = store
            .validate_application_instance_cert(&cert, policy, None, None)
            .expect_err("a verification override must not permit a retired policy");
        assert_eq!(error.status(), StatusCode::BadSecurityPolicyRejected);
    }
    let error = store
        .validate_application_instance_cert(&cert, SecurityPolicy::Basic256Sha256, None, None)
        .expect_err("verification override is not part of the validated certificate profile");
    assert_eq!(error.status(), StatusCode::BadNotSupported);
    store.set_skip_verify_certs(false);
    store.validate_application_instance_cert(&cert, SecurityPolicy::Basic256Sha256, None, None)?;
    Ok(())
}

/// A completed RSA signature must retain its real backing after its construction scope retires.
#[test]
fn actual_rsa_signature_result_keeps_original_credit_until_final_owner_retires(
) -> opcua_types::EncodingResult<()> {
    let root161 =
        ng_gateway_runtime::admission::ByteBudget::control_bytes().expect("test root layout");
    let budget = ng_gateway_runtime::admission::ByteBudget::try_new(
        root161.checked_add(1024 * 1024).expect("test quota total"),
    )
    .expect("test budget admission");
    let key = PrivateKey::generate(2048, opcua_types::admission::DecodeScope::new(&budget))?;
    let baseline = budget.used_bytes();
    let signature = {
        let scope = opcua_types::admission::DecodeScope::new(&budget);
        crate::create_signature_data(
            &key,
            scope,
            SecurityPolicy::Basic256Sha256,
            b"original contained certificate bytes",
            &[0x5au8; 32],
        )?
    };
    assert_eq!(signature.signature.len(), key.size());
    let retained = signature.signature.len() + signature.algorithm.as_ref().len();
    assert!(budget.used_bytes()>=baseline+retained,
        "actual RSA signature/algorithm bytes outlived their original admission when the factory scope ended");
    drop(signature);
    assert_eq!(budget.used_bytes(), baseline);
    drop(key);
    assert_eq!(budget.used_bytes(), root161);
    Ok(())
}

#[test]
fn session_signature_algorithm_must_match_the_negotiated_policy() -> Result<(), opcua_types::Error>
{
    let (certificate, key) = make_test_cert_2048();
    let nonce = [23; 32];
    for policy in [
        SecurityPolicy::Basic256Sha256,
        SecurityPolicy::Aes128Sha256RsaOaep,
        SecurityPolicy::Aes256Sha256RsaPss,
    ] {
        let signature = crate::create_signature_data(
            &key,
            fixture_scope(),
            policy,
            certificate.as_der(),
            &nonce,
        )?;
        let verify = |data: &SignatureData| {
            crate::verify_signature_data(
                data,
                fixture_scope(),
                policy,
                &certificate,
                &certificate,
                &nonce,
            )
        };
        verify(&signature)?;
        for uri in [crate::algorithms::DSIG_RSA_SHA1, "", "unknown"] {
            let mislabeled = SignatureData {
                algorithm: UAString::from(uri),
                signature: signature.signature.clone(),
            };
            assert_eq!(
                verify(&mislabeled)
                    .expect_err("signature URI mismatch")
                    .status(),
                StatusCode::BadSecurityPolicyRejected
            );
        }
    }
    Ok(())
}

/// Original-domain admission failure retains its typed cause and permits a later healthy signature.
#[test]
fn signature_public_key_admission_preserves_original_cause_and_recovers(
) -> Result<(), Box<dyn std::error::Error>> {
    let (certificate, key) = make_test_cert_2048();
    let nonce = [23u8; 32];
    let signature = crate::create_signature_data(
        &key,
        fixture_scope(),
        SecurityPolicy::Basic256Sha256,
        certificate.as_der(),
        &nonce,
    )?;
    let root162 = ByteBudget::control_bytes().expect("test root layout");
    let budget = ByteBudget::try_new(root162.checked_add(1024 * 1024).expect("test quota total"))
        .expect("test budget admission");
    let full = budget
        .reserve(budget.limit() - budget.used_bytes())
        .ok_or("exhaust original signature domain")?;
    let error = crate::verify_signature_data(
        &signature,
        DecodeScope::new(&budget),
        SecurityPolicy::Basic256Sha256,
        &certificate,
        &certificate,
        &nonce,
    )
    .expect_err("public key admission must refuse before provider work");
    assert_eq!(error.status(), StatusCode::BadEncodingLimitsExceeded);
    assert_eq!(budget.used_bytes(), budget.limit());
    drop(full);
    crate::verify_signature_data(
        &signature,
        DecodeScope::new(&budget),
        SecurityPolicy::Basic256Sha256,
        &certificate,
        &certificate,
        &nonce,
    )?;
    assert_eq!(budget.used_bytes(), root162);
    Ok(())
}

/// Typed file admission and shared DER ownership retain the original domain through the last alias.
#[test]
fn regular_certificate_file_preserves_typed_quota_and_last_owner(
) -> Result<(), Box<dyn std::error::Error>> {
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("certificate.der");
    let (certificate, _) = make_test_cert_2048();
    std::fs::write(&path, certificate.as_der())?;
    let root163 = ByteBudget::control_bytes().expect("test root layout");
    let budget = ByteBudget::try_new(root163.checked_add(1024 * 1024).expect("test quota total"))
        .expect("test budget admission");
    let exhausted = budget
        .reserve(budget.limit() - budget.used_bytes())
        .ok_or("reserve original file domain")?;
    let error = CertificateStore::read_cert(&path, DecodeScope::new(&budget))
        .expect_err("original file domain must refuse before the DER allocation");
    assert_eq!(error.status(), StatusCode::BadEncodingLimitsExceeded);
    assert_eq!(budget.used_bytes(), budget.limit());
    drop(exhausted);
    let recovered = CertificateStore::read_cert(&path, DecodeScope::new(&budget))?;
    assert_eq!(recovered.as_der(), certificate.as_der());
    let alias = recovered.clone();
    drop(recovered);
    assert!(budget.used_bytes() >= certificate.as_der().len() + root163);
    drop(alias);
    assert_eq!(budget.used_bytes(), root163);
    Ok(())
}

/// Every non-regular path is refused before opening a potentially blocking descriptor.
#[cfg(unix)]
#[test]
fn certificate_file_refuses_symlink_fifo_socket_and_directory(
) -> Result<(), Box<dyn std::error::Error>> {
    let directory = tempfile::tempdir()?;
    let regular = directory.path().join("regular.der");
    let linked = directory.path().join("linked.der");
    let fifo = directory.path().join("pipe.der");
    let socket = directory.path().join("socket.der");
    let folder = directory.path().join("directory.der");
    std::fs::write(&regular, b"not parsed through a symlink")?;
    std::os::unix::fs::symlink(&regular, &linked)?;
    let listener = std::os::unix::net::UnixListener::bind(&socket)?;
    std::fs::create_dir(&folder)?;
    if !std::process::Command::new("mkfifo")
        .arg(&fifo)
        .status()?
        .success()
    {
        return Err("owned FIFO fixture creation failed".into());
    }
    let root164 = ByteBudget::control_bytes().expect("test root layout");
    let budget = ByteBudget::try_new(root164.checked_add(0).expect("test quota total"))
        .expect("test budget admission");
    for path in [linked, fifo, socket, folder] {
        let error = CertificateStore::read_cert(&path, DecodeScope::new(&budget))
            .expect_err("special or linked certificate material is forbidden");
        assert_eq!(error.status(), StatusCode::BadCertificateInvalid);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
    }
    drop(listener);
    Ok(())
}
