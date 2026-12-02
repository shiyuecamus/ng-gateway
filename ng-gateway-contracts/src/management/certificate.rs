//! The public facts returned by management certificate previews.

use serde::{Serialize, Serializer};
use std::fmt::Display;

/// Serialize the validated certificate fields while they still borrow the original upload.
#[derive(Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
pub struct CertificatePreviewView<'a, Names> {
    /// Rendered subject distinguished name.
    #[serde(serialize_with = "display")]
    #[cfg_attr(test, schemars(with = "String"))]
    pub subject: &'a dyn Display,
    /// Rendered issuer distinguished name.
    #[serde(serialize_with = "display")]
    #[cfg_attr(test, schemars(with = "String"))]
    pub issuer: &'a dyn Display,
    /// Certificate serial number in colon-delimited hexadecimal.
    #[serde(serialize_with = "display")]
    #[cfg_attr(test, schemars(with = "String"))]
    pub serial: &'a dyn Display,
    /// Application URIs from the subject alternative names.
    pub application_uris: &'a Names,
    /// DNS names from the subject alternative names.
    pub dns_names: &'a Names,
    /// IP addresses from the subject alternative names.
    pub ip_addresses: &'a Names,
    /// Beginning of the certificate validity interval.
    #[serde(serialize_with = "display")]
    #[cfg_attr(test, schemars(with = "String"))]
    pub not_before: &'a dyn Display,
    /// End of the certificate validity interval.
    #[serde(serialize_with = "display")]
    #[cfg_attr(test, schemars(with = "String"))]
    pub not_after: &'a dyn Display,
    /// Whether the server clock falls inside the certificate validity interval.
    pub valid_now: bool,
    /// SHA-256 fingerprint of the exact DER bytes.
    #[serde(serialize_with = "display")]
    #[cfg_attr(test, schemars(with = "String"))]
    pub sha256_hex: &'a dyn Display,
    /// Public certificate DER in standard Base64.
    #[serde(serialize_with = "display")]
    #[cfg_attr(test, schemars(with = "String"))]
    pub der_base64: &'a dyn Display,
}

fn display<S: Serializer>(value: &&dyn Display, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.collect_str(*value)
}

#[cfg(test)]
mod tests {
    use super::CertificatePreviewView;
    use crate::management::schema;
    use schemars::{json_schema, JsonSchema, Schema, SchemaGenerator};
    use serde_json::json;
    use std::{borrow::Cow, env, error::Error, path::Path};

    /// The transport carries exactly one named binary field in a multipart form.
    struct CertificateUpload;

    impl JsonSchema for CertificateUpload {
        fn schema_name() -> Cow<'static, str> {
            "CertificateUpload".into()
        }

        fn json_schema(_: &mut SchemaGenerator) -> Schema {
            json_schema!({
                "type": "object",
                "minProperties": 1,
                "maxProperties": 1,
                "additionalProperties": {
                    "type": "string",
                    "format": "binary",
                    "minLength": 1,
                    "tsType": "File",
                },
            })
        }
    }

    #[test]
    fn preview_matches_wire() -> Result<(), Box<dyn Error>> {
        let uris = vec!["urn:ng:preview"];
        let dns = vec!["ied.example"];
        let ip = vec!["192.0.2.7", "2001:db8::7"];
        let digest = "ab".repeat(32);
        let view = CertificatePreviewView {
            subject: &"CN=IED",
            issuer: &"CN=Test authority",
            serial: &"01:02",
            application_uris: &uris,
            dns_names: &dns,
            ip_addresses: &ip,
            not_before: &"Jan 1 00:00:00 2025 +00:00",
            not_after: &"Jan 1 00:00:00 2030 +00:00",
            valid_now: true,
            sha256_hex: &digest,
            der_base64: &"AQID",
        };
        let response = serde_json::to_value(&view)?;
        assert_eq!(response["application_uris"], json!(uris));
        assert_eq!(response["ip_addresses"], json!(ip));
        assert_eq!(response["sha256_hex"], digest);
        assert_eq!(response["der_base64"], "AQID");
        assert!(response.get("derBase64").is_none());
        let (mut input, mut output) =
            schema::roots::<CertificateUpload, CertificatePreviewView<'_, Vec<&str>>>()?;
        input["title"] = json!("CertificatePreviewRequest");
        output["title"] = json!("CertificatePreviewView");
        if let Some(path) = env::var_os("NG_GATEWAY_CERTIFICATE_PREVIEW_SCHEMA_OUTPUT") {
            schema::write(Path::new(&path), &input, &output, &response)?;
        }
        Ok(())
    }
}
