use std::str::FromStr;

use crate::SecurityPolicy;
use opcua_types::{MessageSecurityMode, StatusCode, UserTokenType};

#[test]
fn token_policy_resolution_distinguishes_inheritance_from_explicit_none(
) -> Result<(), opcua_types::Error> {
    let basic = SecurityPolicy::Basic256Sha256;
    let pss = SecurityPolicy::Aes256Sha256RsaPss;
    let none = SecurityPolicy::None;
    let sign = MessageSecurityMode::Sign;
    let encrypted = MessageSecurityMode::SignAndEncrypt;
    let plain = MessageSecurityMode::None;
    for kind in [UserTokenType::UserName, UserTokenType::IssuedToken] {
        assert_eq!(basic.resolve_user_token(sign, kind, "")?, basic);
        assert_eq!(basic.resolve_user_token(sign, kind, pss.to_uri())?, pss);
        assert_eq!(
            basic.resolve_user_token(encrypted, kind, none.to_uri())?,
            none
        );
        assert_eq!(none.resolve_user_token(plain, kind, "")?, none);
        assert_eq!(none.resolve_user_token(plain, kind, basic.to_uri())?, basic);
        assert_eq!(
            basic
                .resolve_user_token(sign, kind, none.to_uri())
                .unwrap_err()
                .status(),
            StatusCode::BadSecurityPolicyRejected
        );
    }
    for (channel, mode, uri) in [(none, plain, ""), (basic, encrypted, none.to_uri())] {
        assert_eq!(
            channel
                .resolve_user_token(mode, UserTokenType::Certificate, uri)
                .unwrap_err()
                .status(),
            StatusCode::BadSecurityPolicyRejected
        );
    }
    assert_eq!(
        none.resolve_user_token(plain, UserTokenType::Certificate, pss.to_uri())?,
        pss
    );
    assert_eq!(
        none.resolve_user_token(plain, UserTokenType::Anonymous, "")?,
        none
    );
    for (channel, mode) in [
        (none, sign),
        (none, encrypted),
        (basic, plain),
        (pss, MessageSecurityMode::Invalid),
    ] {
        assert_eq!(
            channel
                .resolve_user_token(mode, UserTokenType::Anonymous, "")
                .unwrap_err()
                .status(),
            StatusCode::BadSecurityModeRejected
        );
    }
    Ok(())
}

#[test]
fn is_deprecated() {
    // Deprecated
    assert!(SecurityPolicy::Basic256.is_deprecated());
    assert!(SecurityPolicy::Basic128Rsa15.is_deprecated());
    // Not deprecated
    assert!(!SecurityPolicy::None.is_deprecated());
    assert!(!SecurityPolicy::Basic256Sha256.is_deprecated());
    assert!(!SecurityPolicy::Aes128Sha256RsaOaep.is_deprecated());
    assert!(!SecurityPolicy::Aes256Sha256RsaPss.is_deprecated());
}

#[test]
fn from_str() {
    // Invalid from_str
    assert_eq!(
        SecurityPolicy::from_str("").unwrap(),
        SecurityPolicy::Unknown
    );
    assert_eq!(
        SecurityPolicy::from_str("none").unwrap(),
        SecurityPolicy::Unknown
    );
    assert_eq!(
        SecurityPolicy::from_str(" None").unwrap(),
        SecurityPolicy::Unknown
    );
    assert_eq!(
        SecurityPolicy::from_str("Basic256 ").unwrap(),
        SecurityPolicy::Unknown
    );
    assert_eq!(
        SecurityPolicy::from_str("http://opcfoundation.org/UA/SecurityPolicy#").unwrap(),
        SecurityPolicy::Unknown
    );

    // Valid from str will take either the short name or the URI
    assert_eq!(
        SecurityPolicy::from_str("None").unwrap(),
        SecurityPolicy::None
    );
    assert_eq!(
        SecurityPolicy::from_str("http://opcfoundation.org/UA/SecurityPolicy#None").unwrap(),
        SecurityPolicy::None
    );
    assert_eq!(
        SecurityPolicy::from_str("Basic128Rsa15").unwrap(),
        SecurityPolicy::Basic128Rsa15
    );
    assert_eq!(
        SecurityPolicy::from_str("http://opcfoundation.org/UA/SecurityPolicy#Basic128Rsa15")
            .unwrap(),
        SecurityPolicy::Basic128Rsa15
    );
    assert_eq!(
        SecurityPolicy::from_str("Basic256").unwrap(),
        SecurityPolicy::Basic256
    );
    assert_eq!(
        SecurityPolicy::from_str("http://opcfoundation.org/UA/SecurityPolicy#Basic256").unwrap(),
        SecurityPolicy::Basic256
    );
    assert_eq!(
        SecurityPolicy::from_str("Basic256Sha256").unwrap(),
        SecurityPolicy::Basic256Sha256
    );
    assert_eq!(
        SecurityPolicy::from_str("http://opcfoundation.org/UA/SecurityPolicy#Basic256Sha256")
            .unwrap(),
        SecurityPolicy::Basic256Sha256
    );
    assert_eq!(
        SecurityPolicy::from_str("Aes128-Sha256-RsaOaep").unwrap(),
        SecurityPolicy::Aes128Sha256RsaOaep
    );
    assert_eq!(
        SecurityPolicy::from_str(
            "http://opcfoundation.org/UA/SecurityPolicy#Aes128_Sha256_RsaOaep"
        )
        .unwrap(),
        SecurityPolicy::Aes128Sha256RsaOaep
    );
    assert_eq!(
        SecurityPolicy::from_str("Aes256-Sha256-RsaPss").unwrap(),
        SecurityPolicy::Aes256Sha256RsaPss
    );
    assert_eq!(
        SecurityPolicy::from_str("http://opcfoundation.org/UA/SecurityPolicy#Aes256_Sha256_RsaPss")
            .unwrap(),
        SecurityPolicy::Aes256Sha256RsaPss
    );
}

#[test]
fn to_uri() {
    assert_eq!(
        SecurityPolicy::None.to_uri(),
        "http://opcfoundation.org/UA/SecurityPolicy#None"
    );
    assert_eq!(
        SecurityPolicy::Basic128Rsa15.to_uri(),
        "http://opcfoundation.org/UA/SecurityPolicy#Basic128Rsa15"
    );
    assert_eq!(
        SecurityPolicy::Basic256.to_uri(),
        "http://opcfoundation.org/UA/SecurityPolicy#Basic256"
    );
    assert_eq!(
        SecurityPolicy::Basic256Sha256.to_uri(),
        "http://opcfoundation.org/UA/SecurityPolicy#Basic256Sha256"
    );
    assert_eq!(
        SecurityPolicy::Aes128Sha256RsaOaep.to_uri(),
        "http://opcfoundation.org/UA/SecurityPolicy#Aes128_Sha256_RsaOaep"
    );
    assert_eq!(
        SecurityPolicy::Aes256Sha256RsaPss.to_uri(),
        "http://opcfoundation.org/UA/SecurityPolicy#Aes256_Sha256_RsaPss"
    );
}

#[test]
fn is_valid_keylength() {
    for policy in [
        SecurityPolicy::Basic128Rsa15,
        SecurityPolicy::Basic256,
        SecurityPolicy::Unknown,
    ] {
        assert!(!policy.is_supported());
        for bits in [512, 1024, 2048, 4096] {
            assert!(!policy.is_valid_keylength(bits));
        }
    }

    assert!(SecurityPolicy::Basic256Sha256.is_valid_keylength(2048));
    assert!(SecurityPolicy::Basic256Sha256.is_valid_keylength(4096));
    assert!(!SecurityPolicy::Basic256Sha256.is_valid_keylength(1024));
    assert!(!SecurityPolicy::Basic256Sha256.is_valid_keylength(8192));

    assert!(SecurityPolicy::Aes128Sha256RsaOaep.is_valid_keylength(2048));
    assert!(SecurityPolicy::Aes128Sha256RsaOaep.is_valid_keylength(4096));
    assert!(!SecurityPolicy::Aes128Sha256RsaOaep.is_valid_keylength(1024));
    assert!(!SecurityPolicy::Aes128Sha256RsaOaep.is_valid_keylength(8192));

    assert!(SecurityPolicy::Aes256Sha256RsaPss.is_valid_keylength(2048));
    assert!(SecurityPolicy::Aes256Sha256RsaPss.is_valid_keylength(4096));
    assert!(!SecurityPolicy::Aes256Sha256RsaPss.is_valid_keylength(1024));
    assert!(!SecurityPolicy::Aes256Sha256RsaPss.is_valid_keylength(8192));
}
