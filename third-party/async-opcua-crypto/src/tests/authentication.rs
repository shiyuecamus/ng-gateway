use opcua_types::{
    admission::{DecodeScope, Decoded},
    extension_object::{body::ExtensionBody, ExtensionObject},
    ByteString, MessageSecurityMode, StatusCode, UAString, UserNameIdentityToken, UserTokenType,
};
use std::mem::size_of;

use crate::{
    algorithms::{ENC_RSA_15, ENC_RSA_OAEP, ENC_RSA_OAEP_SHA256},
    legacy_decrypt_secret, random,
    rsa_key::{PrivateKey, RsaEncryptionAlgorithm, RsaSignatureAlgorithm},
    tests::{fixture_scope, make_test_cert_2048},
    LegacyEncryptedSecret, SecurityPolicy,
};

fn encrypted_legacy_fixture(
    payload: &[u8],
    cert: &crate::X509,
) -> Result<ByteString, Box<dyn std::error::Error>> {
    let policy = SecurityPolicy::Basic256Sha256;
    let key = cert.public_key(fixture_scope())?;
    let size = policy.calculate_cipher_text_size(payload.len(), &key)?;
    let mut ciphertext = vec![0; size];
    let actual = policy.asymmetric_encrypt(&key, payload, &mut ciphertext)?;
    assert_eq!(actual, ciphertext.len());
    Ok(ByteString::from(ciphertext))
}

#[test]
fn legacy_secret_payload_short_nonce_frame_returns_typed_error(
) -> Result<(), Box<dyn std::error::Error>> {
    let (cert, key) = make_test_cert_2048();
    let ciphertext = encrypted_legacy_fixture(&0u32.to_le_bytes(), &cert)?;
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        crate::user_identity::legacy_secret_decrypt::<crate::policy::aes::OaepSha1>(
            &ciphertext,
            &[0x5a; 32],
            &key,
            fixture_scope(),
        )
    }));
    assert!(result.is_ok(), "untrusted decrypted length caused a panic");
    let failure = result
        .map_err(|_| "legacy payload parser panicked")?
        .err()
        .ok_or("nonce-less encrypted payload was accepted")?;
    assert_eq!(failure.status(), StatusCode::BadIdentityTokenInvalid);
    Ok(())
}

#[test]
fn legacy_secret_payload_malformed_fields_have_uniform_identity_status(
) -> Result<(), Box<dyn std::error::Error>> {
    let (cert, key) = make_test_cert_2048();
    let nonce = [0x5a; 32];
    let mut outside = u32::MAX.to_le_bytes().to_vec();
    outside.extend_from_slice(&nonce);
    let mut bad_padding = 32u32.to_le_bytes().to_vec();
    bad_padding.extend_from_slice(&nonce);
    bad_padding.push(1);
    let mut wrong_nonce = 32u32.to_le_bytes().to_vec();
    wrong_nonce.extend_from_slice(&[0x5b; 32]);
    for payload in [outside, bad_padding, wrong_nonce] {
        let ciphertext = encrypted_legacy_fixture(&payload, &cert)?;
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            crate::user_identity::legacy_secret_decrypt::<crate::policy::aes::OaepSha1>(
                &ciphertext,
                &nonce,
                &key,
                fixture_scope(),
            )
        }));
        assert!(result.is_ok(), "untrusted decrypted length caused a panic");
        let failure = result
            .map_err(|_| "legacy payload parser panicked")?
            .err()
            .ok_or("malformed encrypted payload was accepted")?;
        assert_eq!(
            failure.status(),
            StatusCode::BadIdentityTokenInvalid,
            "identity token failures must be uniform"
        );
    }
    Ok(())
}

#[test]
fn legacy_secret_payload_zero_padding_preserves_secret_and_last_nonce(
) -> Result<(), Box<dyn std::error::Error>> {
    let (cert, key) = make_test_cert_2048();
    let secret = b"payload-secret";
    let nonce = [0x5a; 32];
    let mut payload = u32::try_from(secret.len() + nonce.len())?
        .to_le_bytes()
        .to_vec();
    payload.extend_from_slice(secret);
    payload.extend_from_slice(&nonce);
    payload.extend_from_slice(&[0; 7]);
    let ciphertext = encrypted_legacy_fixture(&payload, &cert)?;
    let decoded = crate::user_identity::legacy_secret_decrypt::<crate::policy::aes::OaepSha1>(
        &ciphertext,
        &nonce,
        &key,
        fixture_scope(),
    )?;
    assert_eq!(decoded.as_slice(), secret);
    Ok(())
}

#[test]
fn identity_token_body_unique_extraction_keeps_real_box_backing_and_original_credit(
) -> Result<(), Box<dyn std::error::Error>> {
    const POLICY: &str = "scoped-policy";
    const USER: &str = "scoped-user";
    const PASSWORD: &[u8] = b"scoped-test-credential";
    let context = opcua_types::ContextOwned::new_default(
        opcua_types::namespaces::NamespaceMap::try_default()
            .expect("test namespace root admission"),
        opcua_types::DecodingOptions::default(),
    );
    let budget = context.allocation_budget().clone();
    let baseline = budget.used_bytes();
    let object = ExtensionObject::build(DecodeScope::new(&budget), |scope| {
        let mut password = scope.vector::<u8>(PASSWORD.len())?;
        password.extend_from_slice(PASSWORD);
        Ok(UserNameIdentityToken {
            policy_id: UAString::copy_from(POLICY, scope)?,
            user_name: UAString::copy_from(USER, scope)?,
            password: ByteString::from(password),
            encryption_algorithm: UAString::null(),
        })
    })?;
    let body = ExtensionBody::<UserNameIdentityToken>::try_from(object)
        .map_err(|_| "real identity body has wrong concrete type")?;
    let original_box = body.as_ref() as *const UserNameIdentityToken;
    let original_backing = body.password.as_ref().as_ptr();
    let original_credit = budget.used_bytes();
    let observer = body.clone();
    assert_eq!(budget.used_bytes(), original_credit);
    assert!(std::ptr::eq(observer.as_ref(), original_box));
    let failure = Decoded::<Box<UserNameIdentityToken>>::try_from(body)
        .err()
        .ok_or("shared identity body unexpectedly allowed unique extraction")?;
    assert_eq!(failure.status(), StatusCode::BadInvalidState);
    assert_eq!(observer.password.as_ref(), PASSWORD);
    assert_eq!(budget.used_bytes(), original_credit);
    let body = observer;
    let pressure = budget
        .reserve(budget.limit() - budget.used_bytes())
        .ok_or("cannot saturate the original fixture domain")?;
    let unique = Decoded::<Box<UserNameIdentityToken>>::try_from(body)
        .map_err(|_| "unshared real identity body did not extract without a new allocation")?;
    assert!(std::ptr::eq(unique.as_ref().as_ref(), original_box));
    assert_eq!(unique.password.as_ref().as_ptr(), original_backing);
    assert_eq!(unique.password.as_ref(), PASSWORD);
    let owned = size_of::<UserNameIdentityToken>() + POLICY.len() + USER.len() + PASSWORD.len();
    assert_eq!(
        budget.used_bytes(),
        baseline + pressure.bytes() + owned,
        "unique extraction refunded retained Box/backing or kept destroyed Arc credit"
    );
    drop(pressure);
    assert_eq!(budget.used_bytes(), baseline + owned);
    drop(unique);
    assert_eq!(budget.used_bytes(), baseline);
    Ok(())
}

#[test]
fn rsa_rejects_sha1_signatures_and_preserves_encryption() -> Result<(), Box<dyn std::error::Error>>
{
    let (cert, key) = make_test_cert_2048();
    let public = cert.public_key(fixture_scope())?;
    let message = b"OPC UA signature and encryption";
    let mut signature = vec![0xa5; key.size()];
    for length in [0, key.size()] {
        assert_eq!(
            key.sign(
                RsaSignatureAlgorithm::Pkcs1Sha1,
                message,
                &mut signature[..length]
            )
            .err()
            .map(|error| error.status()),
            Some(StatusCode::BadSecurityPolicyRejected)
        );
        assert!(signature.iter().all(|byte| *byte == 0xa5));
    }
    for algorithm in [
        RsaSignatureAlgorithm::Pkcs1Sha256,
        RsaSignatureAlgorithm::PssSha256,
    ] {
        assert_eq!(key.sign(algorithm, message, &mut signature)?, key.size());
        assert!(public.verify(algorithm, message, &signature));
        assert!(!public.verify(RsaSignatureAlgorithm::Pkcs1Sha1, message, &signature));
        signature[0] ^= 1;
        assert!(!public.verify(algorithm, message, &signature));
    }
    for algorithm in [
        RsaEncryptionAlgorithm::Pkcs1v15,
        RsaEncryptionAlgorithm::OaepSha1,
        RsaEncryptionAlgorithm::OaepSha256,
    ] {
        let mut cipher = vec![0; key.size()];
        let mut plain = [0; 64];
        assert_eq!(public.encrypt(algorithm, message, &mut cipher)?, key.size());
        let written = key.decrypt(algorithm, &cipher, &mut plain)?;
        assert_eq!(&plain[..written], message);
    }
    Ok(())
}

#[test]
fn rsa_generation_rejects_weak_keys_and_preserves_modern_signatures(
) -> Result<(), Box<dyn std::error::Error>> {
    for bits in [1024, 1536, 2047] {
        assert_eq!(
            PrivateKey::generate(bits, fixture_scope())
                .err()
                .map(|error| error.status()),
            Some(StatusCode::BadSecurityPolicyRejected)
        );
    }
    let modern = aws_lc_rs::signature::RsaKeyPair::generate(aws_lc_rs::rsa::KeySize::Rsa2048)
        .map_err(|_| "modern generation failed")?;
    assert_eq!(modern.public_modulus_len(), 256);
    let mut signature = vec![0; modern.public_modulus_len()];
    for (encoding, verification) in [
        (
            &aws_lc_rs::signature::RSA_PKCS1_SHA256,
            &aws_lc_rs::signature::RSA_PKCS1_2048_8192_SHA256,
        ),
        (
            &aws_lc_rs::signature::RSA_PSS_SHA256,
            &aws_lc_rs::signature::RSA_PSS_2048_8192_SHA256,
        ),
    ] {
        modern
            .sign(
                encoding,
                &aws_lc_rs::rand::SystemRandom::new(),
                b"modern OPC RSA profile",
                &mut signature,
            )
            .map_err(|_| "modern signing failed")?;
        aws_lc_rs::signature::UnparsedPublicKey::new(
            verification,
            aws_lc_rs::signature::KeyPair::public_key(&modern).as_ref(),
        )
        .verify(b"modern OPC RSA profile", &signature)
        .map_err(|_| "modern signature rejected")?;
    }
    Ok(())
}

#[test]
fn user_name_identity_token_valid() {
    let mut id = UserNameIdentityToken {
        policy_id: UAString::null(),
        user_name: UAString::null(),
        password: ByteString::null(),
        encryption_algorithm: UAString::null(),
    };
    assert!(!id.is_valid());
    id.user_name = UAString::from("x");
    assert!(!id.is_valid());
    id.user_name = UAString::null();
    id.password = ByteString::from(b"xyz");
    assert!(!id.is_valid());
    id.user_name = UAString::from("x");
    assert!(id.is_valid());
}

#[test]
fn user_name_identity_token_encrypted() -> Result<(), Box<dyn std::error::Error>> {
    let password = b"abcdef123456";
    let nonce = random::byte_string(32);
    let (cert, pkey) = make_test_cert_2048();
    let cert = Some(cert);
    let encrypt = |channel: SecurityPolicy, token: Option<SecurityPolicy>| {
        let mode = if channel == SecurityPolicy::None {
            MessageSecurityMode::None
        } else {
            MessageSecurityMode::SignAndEncrypt
        };
        let user_token_policy = opcua_types::UserTokenPolicy {
            policy_id: UAString::from("x"),
            token_type: UserTokenType::UserName,
            issued_token_type: UAString::null(),
            issuer_endpoint_url: UAString::null(),
            security_policy_uri: token
                .map_or_else(UAString::null, |policy| UAString::from(policy.to_uri())),
        };
        LegacyEncryptedSecret::encrypt(
            &fixture_scope(),
            channel,
            mode,
            &user_token_policy,
            nonce.as_ref(),
            &cert,
            password,
        )
    };

    // A missing token policy inherits the channel policy. Explicit None does not.
    let unsecured = SecurityPolicy::None;
    let basic = SecurityPolicy::Basic256Sha256;
    let oaep = SecurityPolicy::Aes128Sha256RsaOaep;
    let pss = SecurityPolicy::Aes256Sha256RsaPss;
    for (channel, policy, encryption) in [
        (unsecured, None, None),
        (unsecured, Some(unsecured), None),
        (unsecured, Some(basic), Some(ENC_RSA_OAEP)),
        (oaep, None, Some(ENC_RSA_OAEP)),
        (pss, Some(basic), Some(ENC_RSA_OAEP)),
        (basic, Some(pss), Some(ENC_RSA_OAEP_SHA256)),
        (basic, Some(unsecured), None),
    ] {
        let token = encrypt(channel, policy)?;
        if let Some(algorithm) = encryption {
            assert_eq!(token.encryption_algorithm.as_ref(), algorithm);
            assert_ne!(token.secret.as_ref(), password);
        } else {
            assert!(token.encryption_algorithm.is_null());
            assert_eq!(token.secret.as_ref(), password);
        }
        let secret = legacy_decrypt_secret(&token, fixture_scope(), nonce.as_ref(), &pkey)?;
        assert_eq!(secret.as_slice(), password);
    }

    let mut retired_token = encrypt(unsecured, Some(basic))?;
    retired_token.encryption_algorithm = UAString::from(ENC_RSA_15);
    assert_eq!(
        legacy_decrypt_secret(&retired_token, fixture_scope(), nonce.as_ref(), &pkey)
            .err()
            .map(|error| error.status()),
        Some(StatusCode::BadSecurityPolicyRejected)
    );

    for retired in [SecurityPolicy::Basic128Rsa15, SecurityPolicy::Basic256] {
        for (channel, policy) in [
            (unsecured, Some(retired)),
            (basic, Some(retired)),
            (retired, None),
            (retired, Some(basic)),
            (retired, Some(unsecured)),
        ] {
            assert_eq!(
                encrypt(channel, policy).err().map(|error| error.status()),
                Some(StatusCode::BadSecurityPolicyRejected),
                "channel={channel:?}, token={policy:?}",
            );
        }
    }
    Ok(())
}
