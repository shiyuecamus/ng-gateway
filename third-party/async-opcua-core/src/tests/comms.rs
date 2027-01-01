use opcua_crypto::SecurityPolicy;
use opcua_types::{ByteString, MessageSecurityMode, StatusCode};

use crate::comms::secure_channel::*;

#[test]
fn deprecated_channel_policies_reject_nonce_setup() {
    for policy in [SecurityPolicy::Basic128Rsa15, SecurityPolicy::Basic256] {
        let mut channel = SecureChannel::new_no_certificate_store(Role::Server);
        channel.set_security_mode(MessageSecurityMode::SignAndEncrypt);
        channel.set_security_policy(policy);
        let nonce = ByteString::from(vec![0; policy.secure_channel_nonce_length()]);
        assert_eq!(
            channel.create_random_nonce(),
            Err(StatusCode::BadSecurityPolicyRejected)
        );
        assert_eq!(
            channel
                .validate_secure_channel_nonce_length(&nonce)
                .err()
                .map(|e| e.status()),
            Some(StatusCode::BadSecurityPolicyRejected)
        );
        assert_eq!(
            channel.set_local_nonce(nonce.as_ref()),
            Err(StatusCode::BadSecurityPolicyRejected)
        );
        assert_eq!(
            channel.set_remote_nonce(nonce.as_ref()),
            Err(StatusCode::BadSecurityPolicyRejected)
        );
        assert!(channel.local_nonce().is_empty() && channel.remote_nonce().is_empty());
    }
}

#[test]
fn modern_channel_policies_require_32_byte_nonces() -> Result<(), StatusCode> {
    for policy in [
        SecurityPolicy::Basic256Sha256,
        SecurityPolicy::Aes128Sha256RsaOaep,
        SecurityPolicy::Aes256Sha256RsaPss,
    ] {
        let mut channel = SecureChannel::new_no_certificate_store(Role::Server);
        channel.set_security_mode(MessageSecurityMode::SignAndEncrypt);
        channel.set_security_policy(policy);
        for nonce in std::iter::once(ByteString::null()).chain(
            [0, 1, 15, 16, 17, 31, 33]
                .into_iter()
                .map(|len| ByteString::from(vec![0; len])),
        ) {
            assert_eq!(
                channel
                    .validate_secure_channel_nonce_length(&nonce)
                    .err()
                    .map(|e| e.status()),
                Some(StatusCode::BadNonceInvalid)
            );
        }
        channel.validate_secure_channel_nonce_length(&ByteString::from(vec![0; 32]))?;
    }
    Ok(())
}

#[test]
fn secure_channel_nonce_none() {
    // When the security policy is none, you can set the nonce, but it doesn't care what length it is
    let mut sc =
        SecureChannel::new_no_certificate_store(crate::comms::secure_channel::Role::Server);
    sc.set_security_mode(MessageSecurityMode::None);
    sc.set_security_policy(SecurityPolicy::None);
    // Nonce which is 32 bytes long is good
    assert!(sc
        .validate_secure_channel_nonce_length(&ByteString::from(
            b"01234567890123456789012345678901"
        ))
        .is_ok());
    // Nonce which is not 32 bytes long is good
    assert!(sc
        .validate_secure_channel_nonce_length(&ByteString::from(b"012"))
        .is_ok());
    assert!(sc
        .validate_secure_channel_nonce_length(&ByteString::from(b""))
        .is_ok());
}
