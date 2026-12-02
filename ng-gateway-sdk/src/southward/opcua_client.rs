//! Read-only public identity exported by the OPC UA client driver.

use crate::capability::{Definition, ResourcePermission};
use ng_gateway_models::artifact_platform::BinaryOsType;
use serde::{Deserialize, Serialize};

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
