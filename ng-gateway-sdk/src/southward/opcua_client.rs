//! Read-only public identity exported by the OPC UA client driver.

use crate::{
    capability::{Definition, ResourcePermission},
    engineering::AssetDigest,
};
use ng_gateway_models::artifact_platform::BinaryOsType;
use serde::{Deserialize, Serialize};

/// An immutable, non-secret local profile reference. The digest names the exact, randomly
/// salted deployment file. No material is supplied by a channel, draft or directory item.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum Authentication {
    /// No user credentials.
    Anonymous,
    /// A restricted user/password profile.
    UserPassword {
        /// SHA-256 of the private local profile.
        credential_ref: AssetDigest,
    },
    /// An externally provisioned opaque identity token.
    IssuedToken {
        /// SHA-256 of the private local profile.
        credential_ref: AssetDigest,
    },
    /// User signing identity, independent of the application certificate.
    Certificate {
        /// SHA-256 of the private local profile.
        credential_ref: AssetDigest,
    },
}

impl Authentication {
    /// Return the immutable local reference, absent only for anonymous sessions.
    pub const fn reference(self) -> Option<AssetDigest> {
        match self {
            Self::Anonymous => None,
            Self::UserPassword { credential_ref }
            | Self::IssuedToken { credential_ref }
            | Self::Certificate { credential_ref } => Some(credential_ref),
        }
    }
}

pub const CAPABILITY_PUBLIC_CERTIFICATE_BOOT: &str =
    "ng:southward:opcua-client:public-certificate:boot";

/// Public identity is connector-owned and remains observable before an IED is ready.
pub const PUBLIC_CERTIFICATE_CAPABILITIES: &[Definition] = &[Definition {
    id: CAPABILITY_PUBLIC_CERTIFICATE_BOOT,
    permission_scope: "channel:read",
    resource_permission: Some(ResourcePermission {
        resource: "CHANNEL",
        operation: "READ",
    }),
    platforms: &[
        BinaryOsType::Linux,
        BinaryOsType::Windows,
        BinaryOsType::Mac,
    ],
    request_schema: r#"{"type":"null"}"#,
    response_schema: r#"{"oneOf":[{"type":"object","additionalProperties":false,"required":["mode"],"properties":{"mode":{"const":"none"}}},{"type":"object","additionalProperties":false,"required":["mode","der_base64","sha256_hex"],"properties":{"mode":{"const":"secure"},"der_base64":{"type":"string","maxLength":90000},"sha256_hex":{"type":"string","pattern":"^[0-9a-f]{64}$"}}}]}"#,
    max_request_bytes: 4,
    max_response_bytes: 96 * 1024,
    timeout_ms: 5000,
    requires_ready: false,
}];

/// The exact identity mode bound to one channel instance.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "camelCase", deny_unknown_fields)]
pub enum ClientIdentity {
    None,
    Secure {
        der_base64: String,
        sha256_hex: String,
    },
}
