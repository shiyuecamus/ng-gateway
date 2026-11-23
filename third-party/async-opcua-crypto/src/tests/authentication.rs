use crate::tests::fixture_scope;
use opcua_types::{
    admission::{DecodeScope, Decoded},
    extension_object::{body::ExtensionBody, ExtensionObject},
    ByteString, MessageSecurityMode, UAString, UserNameIdentityToken, UserTokenType,
};
use std::mem::size_of;

use crate::{
    self as crypto, legacy_decrypt_secret, random, tests::*, LegacyEncryptedSecret, SecurityPolicy,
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
    assert_eq!(
        failure.status(),
        opcua_types::StatusCode::BadIdentityTokenInvalid
    );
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
            opcua_types::StatusCode::BadIdentityTokenInvalid,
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
    assert_eq!(failure.status(), opcua_types::StatusCode::BadInvalidState);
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
fn aws_lc_explicit_legacy_profile_preserves_normal_key_rejection_and_required_primitives(
) -> Result<(), Box<dyn std::error::Error>> {
    let (_, fixture) = make_test_cert_1024();
    let temporary = fixture_scope();
    let encoded = fixture.pkcs8_der(&temporary)?;
    let der = encoded.as_slice();
    assert!(aws_lc_rs::signature::RsaKeyPair::from_pkcs8(der).is_err());
    assert!(aws_lc_rs::rsa::PrivateDecryptingKey::from_pkcs8(der).is_err());
    let signing = aws_lc_rs::signature::RsaKeyPair::from_legacy_pkcs8(der)
        .map_err(|_| "explicit legacy signing import failed")?;
    let decrypting = aws_lc_rs::rsa::PrivateDecryptingKey::from_legacy_pkcs8(der)
        .map_err(|_| "explicit legacy decrypting import failed")?;
    assert_eq!(signing.public_modulus_len(), 128);
    let public = decrypting.public_key();
    let public_der =
        aws_lc_rs::encoding::AsDer::<aws_lc_rs::encoding::PublicKeyX509Der>::as_der(&public)
            .map_err(|_| "legacy SPKI encoding failed")?;
    assert!(aws_lc_rs::rsa::PublicEncryptingKey::from_der(public_der.as_ref()).is_err());
    let public = aws_lc_rs::rsa::PublicEncryptingKey::from_legacy_der(public_der.as_ref())
        .map_err(|_| "explicit legacy public import failed")?;
    let message = b"explicit deprecated OPC RSA profile";
    let mut signature = vec![0; signing.public_modulus_len()];
    signing
        .sign(
            &aws_lc_rs::signature::RSA_PKCS1_SHA1_FOR_LEGACY_USE_ONLY,
            &aws_lc_rs::rand::SystemRandom::new(),
            message,
            &mut signature,
        )
        .map_err(|_| "legacy SHA1 signing failed")?;
    let verifier = aws_lc_rs::signature::UnparsedPublicKey::new(
        &aws_lc_rs::signature::RSA_PKCS1_1024_8192_SHA1_FOR_LEGACY_USE_ONLY,
        aws_lc_rs::signature::KeyPair::public_key(&signing).as_ref(),
    );
    verifier
        .verify(message, &signature)
        .map_err(|_| "legacy SHA1 signature rejected")?;
    signature[0] ^= 1;
    assert!(verifier.verify(message, &signature).is_err());
    let encrypting = aws_lc_rs::rsa::Pkcs1PublicEncryptingKey::new(public.clone())
        .map_err(|_| "legacy PKCS1 encryption setup failed")?;
    let decrypt = aws_lc_rs::rsa::Pkcs1PrivateDecryptingKey::new(decrypting.clone())
        .map_err(|_| "legacy PKCS1 decryption setup failed")?;
    let mut ciphertext = vec![0; encrypting.ciphertext_size()];
    let ciphertext = encrypting
        .encrypt(message, &mut ciphertext)
        .map_err(|_| "legacy PKCS1 encryption failed")?;
    let mut plaintext = vec![0; decrypt.min_output_size()];
    assert_eq!(
        decrypt
            .decrypt(ciphertext, &mut plaintext)
            .map_err(|_| "legacy PKCS1 decryption failed")?,
        message
    );
    let encrypting = aws_lc_rs::rsa::OaepPublicEncryptingKey::new(public)
        .map_err(|_| "legacy OAEP setup failed")?;
    assert_eq!(
        encrypting.max_plaintext_size(&aws_lc_rs::rsa::OAEP_SHA512_MGF1SHA512),
        0,
        "too-small legacy OAEP key must not underflow"
    );
    let decrypt = aws_lc_rs::rsa::OaepPrivateDecryptingKey::new(decrypting)
        .map_err(|_| "legacy OAEP decrypt setup failed")?;
    for algorithm in [
        &aws_lc_rs::rsa::OAEP_SHA1_MGF1SHA1,
        &aws_lc_rs::rsa::OAEP_SHA256_MGF1SHA256,
    ] {
        let mut ciphertext = vec![0; encrypting.ciphertext_size()];
        let ciphertext = encrypting
            .encrypt(algorithm, message, &mut ciphertext, None)
            .map_err(|_| "legacy OAEP encryption failed")?;
        let mut plaintext = vec![0; decrypt.min_output_size()];
        assert_eq!(
            decrypt
                .decrypt(algorithm, ciphertext, &mut plaintext, None)
                .map_err(|_| "legacy OAEP decryption failed")?,
            message
        );
    }
    Ok(())
}

#[test]
fn aws_lc_explicit_legacy_generation_does_not_change_normal_generation(
) -> Result<(), Box<dyn std::error::Error>> {
    let legacy = aws_lc_rs::signature::RsaKeyPair::generate_legacy(1024)
        .map_err(|_| "explicit legacy generation failed")?;
    assert_eq!(legacy.public_modulus_len(), 128);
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
fn user_name_identity_token_encrypted() {
    let password = String::from("abcdef123456");
    let nonce = random::byte_string(20);
    let (cert, pkey) = make_test_cert_1024();
    let cert = Some(cert);

    let mut user_token_policy = opcua_types::UserTokenPolicy {
        policy_id: UAString::from("x"),
        token_type: UserTokenType::UserName,
        issued_token_type: UAString::null(),
        issuer_endpoint_url: UAString::null(),
        security_policy_uri: UAString::null(),
    };

    // These tests correspond to rows in OPC UA Part 4, table 179. Using various combinations
    // of secure channel security policy and user token security policy, we expect plaintext,
    // or the correct encryption to happen.

    // #1 This should be plaintext since channel security policy is none, token policy is empty
    let scope = fixture_scope();
    let token = LegacyEncryptedSecret::encrypt(
        &scope,
        SecurityPolicy::None,
        MessageSecurityMode::None,
        &user_token_policy,
        nonce.as_ref(),
        &cert,
        password.as_bytes(),
    )
    .unwrap();
    assert!(token.encryption_algorithm.is_null());
    assert_eq!(token.secret.as_ref(), password.as_bytes());
    let password1 = legacy_decrypt_secret(&token, fixture_scope(), nonce.as_ref(), &pkey).unwrap();
    assert_eq!(password, std::str::from_utf8(password1.as_slice()).unwrap());

    // #2 This should be plaintext since channel security policy is none, token policy is none
    user_token_policy.security_policy_uri = UAString::from(SecurityPolicy::None.to_uri());
    let scope = fixture_scope();
    let token = LegacyEncryptedSecret::encrypt(
        &scope,
        SecurityPolicy::None,
        MessageSecurityMode::None,
        &user_token_policy,
        nonce.as_ref(),
        &cert,
        password.as_bytes(),
    )
    .unwrap();
    assert!(token.encryption_algorithm.is_null());
    assert_eq!(token.secret.as_ref(), password.as_bytes());
    let password1 = legacy_decrypt_secret(&token, fixture_scope(), nonce.as_ref(), &pkey).unwrap();
    assert_eq!(password, std::str::from_utf8(password1.as_slice()).unwrap());

    // #3 This should be Rsa15 since channel security policy is none, token policy is Rsa15
    user_token_policy.security_policy_uri = UAString::from(SecurityPolicy::Basic128Rsa15.to_uri());
    let scope = fixture_scope();
    let token = LegacyEncryptedSecret::encrypt(
        &scope,
        SecurityPolicy::None,
        MessageSecurityMode::None,
        &user_token_policy,
        nonce.as_ref(),
        &cert,
        password.as_bytes(),
    )
    .unwrap();
    assert_eq!(
        token.encryption_algorithm.as_ref(),
        crypto::algorithms::ENC_RSA_15
    );
    let password1 = legacy_decrypt_secret(&token, fixture_scope(), nonce.as_ref(), &pkey).unwrap();
    assert_eq!(password, std::str::from_utf8(password1.as_slice()).unwrap());

    // #4 This should be Rsa-15 since channel security policy is Rsa15, token policy is empty
    user_token_policy.security_policy_uri = UAString::null();
    let scope = fixture_scope();
    let token = LegacyEncryptedSecret::encrypt(
        &scope,
        SecurityPolicy::Basic128Rsa15,
        MessageSecurityMode::SignAndEncrypt,
        &user_token_policy,
        nonce.as_ref(),
        &cert,
        password.as_bytes(),
    )
    .unwrap();
    assert_eq!(
        token.encryption_algorithm.as_ref(),
        crypto::algorithms::ENC_RSA_15
    );
    let password1 = legacy_decrypt_secret(&token, fixture_scope(), nonce.as_ref(), &pkey).unwrap();
    assert_eq!(password, std::str::from_utf8(password1.as_slice()).unwrap());

    // #5 This should be Rsa-OAEP since channel security policy is Rsa-15, token policy is Rsa-OAEP
    user_token_policy.security_policy_uri = UAString::from(SecurityPolicy::Basic256Sha256.to_uri());
    let scope = fixture_scope();
    let token = LegacyEncryptedSecret::encrypt(
        &scope,
        SecurityPolicy::Basic128Rsa15,
        MessageSecurityMode::SignAndEncrypt,
        &user_token_policy,
        nonce.as_ref(),
        &cert,
        password.as_bytes(),
    )
    .unwrap();
    assert_eq!(
        token.encryption_algorithm.as_ref(),
        crypto::algorithms::ENC_RSA_OAEP
    );
    let password1 = legacy_decrypt_secret(&token, fixture_scope(), nonce.as_ref(), &pkey).unwrap();
    assert_eq!(password, std::str::from_utf8(password1.as_slice()).unwrap());

    // #6 This should be Rsa-OAEP since channel security policy is Rsa-OAEP,  token policy is Rsa-OAEP
    user_token_policy.security_policy_uri =
        UAString::from(SecurityPolicy::Aes256Sha256RsaPss.to_uri());
    let scope = fixture_scope();
    let token = LegacyEncryptedSecret::encrypt(
        &scope,
        SecurityPolicy::Basic256Sha256,
        MessageSecurityMode::SignAndEncrypt,
        &user_token_policy,
        nonce.as_ref(),
        &cert,
        password.as_bytes(),
    )
    .unwrap();
    assert_eq!(
        token.encryption_algorithm.as_ref(),
        crypto::algorithms::ENC_RSA_OAEP_SHA256
    );
    let password1 = legacy_decrypt_secret(&token, fixture_scope(), nonce.as_ref(), &pkey).unwrap();
    assert_eq!(password, std::str::from_utf8(password1.as_slice()).unwrap());

    // #7 This should be None since channel security policy is Rsa-15, token policy is None
    user_token_policy.security_policy_uri = UAString::from(SecurityPolicy::None.to_uri());
    let scope = fixture_scope();
    let token = LegacyEncryptedSecret::encrypt(
        &scope,
        SecurityPolicy::Basic128Rsa15,
        MessageSecurityMode::SignAndEncrypt,
        &user_token_policy,
        nonce.as_ref(),
        &cert,
        password.as_bytes(),
    )
    .unwrap();
    assert!(token.encryption_algorithm.is_empty());
    let password1 = legacy_decrypt_secret(&token, fixture_scope(), nonce.as_ref(), &pkey).unwrap();
    assert_eq!(password, std::str::from_utf8(password1.as_slice()).unwrap());
}
