// OPCUA for Rust
// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2017-2024 Adam Lock

use opcua_types::extension_object::{body::ExtensionBody, ExtensionObject};
use opcua_types::{
    AnonymousIdentityToken, IssuedIdentityToken, UserNameIdentityToken, X509IdentityToken,
};

pub(crate) const POLICY_ID_ANONYMOUS: &str = "anonymous";
pub(crate) const POLICY_ID_USER_PASS_NONE: &str = "userpass_none";
pub(crate) const POLICY_ID_USER_PASS_RSA_15: &str = "userpass_rsa_15";
pub(crate) const POLICY_ID_USER_PASS_RSA_OAEP: &str = "userpass_rsa_oaep";
pub(crate) const POLICY_ID_USER_PASS_RSA_OAEP_SHA256: &str = "userpass_rsa_oaep_sha256";
pub(crate) const POLICY_ID_ISSUED_TOKEN_NONE: &str = "userpass_none";
pub(crate) const POLICY_ID_ISSUED_TOKEN_RSA_15: &str = "userpass_rsa_15";
pub(crate) const POLICY_ID_ISSUED_TOKEN_RSA_OAEP: &str = "userpass_rsa_oaep";
pub(crate) const POLICY_ID_ISSUED_TOKEN_RSA_OAEP_SHA256: &str = "userpass_rsa_oaep_sha256";
pub(crate) const POLICY_ID_X509: &str = "x509";

/// Identity token representation on the server, decoded from the client.
pub enum IdentityToken {
    /// No identity token specified at all.
    None,
    /// A null wire token retains the specified implicit anonymous semantics without allocation.
    ImplicitAnonymous,
    /// Identity token for anonymous access.
    Anonymous(ExtensionBody<AnonymousIdentityToken>),
    /// Identity token for user name and password.
    UserName(ExtensionBody<UserNameIdentityToken>),
    /// Identity token for X.509 certificate.
    X509(ExtensionBody<X509IdentityToken>),
    /// Identity token for an issued identity token, i.e. OAuth.
    IssuedToken(ExtensionBody<IssuedIdentityToken>),
    /// Invalid identity token with some unknown structure.
    Invalid(ExtensionObject),
}

impl From<ExtensionObject> for IdentityToken {
    fn from(object: ExtensionObject) -> Self {
        if object.is_null() {
            return Self::ImplicitAnonymous;
        }
        let object = match ExtensionBody::<AnonymousIdentityToken>::try_from(object) {
            Ok(body) => return Self::Anonymous(body),
            Err(object) => object,
        };
        let object = match ExtensionBody::<UserNameIdentityToken>::try_from(object) {
            Ok(body) => return Self::UserName(body),
            Err(object) => object,
        };
        let object = match ExtensionBody::<X509IdentityToken>::try_from(object) {
            Ok(body) => return Self::X509(body),
            Err(object) => object,
        };
        let object = match ExtensionBody::<IssuedIdentityToken>::try_from(object) {
            Ok(body) => return Self::IssuedToken(body),
            Err(object) => object,
        };
        Self::Invalid(object)
    }
}
