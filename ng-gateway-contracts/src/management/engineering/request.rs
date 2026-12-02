//! Management inputs for immutable engineering assets and live observations.

use serde::{de::Error as _, Deserialize, Deserializer};
use std::fmt;

/// Immutable asset identity supplied by a management route.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssetPath<Digest> {
    /// Canonical content identity of the source being read.
    pub digest: Digest,
}

/// Admitted original bytes from the single required multipart file field.
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
pub struct AssetUploadRequest<Body> {
    /// The original file backing, admitted before its bytes were accumulated.
    #[cfg_attr(test, schemars(schema_with = "file_schema"))]
    pub file: Body,
}

impl<Body> AssetUploadRequest<Body> {
    /// Multipart field required by the live upload parser.
    pub const FIELD: &'static str = "file";
}

#[cfg(test)]
fn file_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
    schemars::json_schema!({"type": "string", "format": "binary", "tsType": "File"})
}

/// The requested window of server declarations in an immutable asset.
#[derive(Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct AssetPreviewQuery {
    /// Zero-based offset into the retained declaration graph.
    #[serde(default)]
    pub offset: usize,
    /// Explicit bound, or the catalog's default page size.
    pub limit: Option<usize>,
}

/// Select a live association and exact MMS domains for a capture.
#[derive(Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct CaptureRequest<Revision> {
    /// Installed channel that owns the requested association.
    pub channel_id: i32,
    /// Positive installed revision verified by the original capture owner.
    #[cfg_attr(test, schemars(schema_with = "revision_schema"))]
    pub configuration_revision: Revision,
    /// Explicit MMS domains to observe.
    #[serde(deserialize_with = "capture_domains")]
    #[cfg_attr(test, schemars(schema_with = "domains_schema"))]
    pub domains: Vec<String>,
}

#[cfg(test)]
pub(super) fn revision_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
    schemars::json_schema!({
        "type": "string",
        "pattern": "^[1-9][0-9]{0,18}$",
        "format": "gateway-int64-decimal",
    })
}

#[cfg(test)]
pub(super) fn domains_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
    schemars::json_schema!({
        "type": "array",
        "minItems": 1,
        "maxItems": 256,
        "items": {"type": "string", "pattern": "^[A-Za-z0-9_]{1,255}$"},
    })
}

pub(super) fn capture_domains<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Vec<String>, D::Error> {
    struct Domains;

    impl<'de> serde::de::Visitor<'de> for Domains {
        type Value = Vec<String>;

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str("one to 256 exact MMS domains")
        }

        fn visit_seq<A: serde::de::SeqAccess<'de>>(
            self,
            mut sequence: A,
        ) -> Result<Self::Value, A::Error> {
            let mut values = Vec::new();
            while let Some(value) = sequence.next_element::<String>()? {
                if values.len() == 256
                    || value.is_empty()
                    || value.len() > 255
                    || !value
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
                {
                    return Err(A::Error::custom(
                        "capture domains exceed their native count or name bound",
                    ));
                }
                values.try_reserve(1).map_err(A::Error::custom)?;
                values.push(value);
            }
            if values.is_empty() {
                return Err(A::Error::custom("capture domains are empty"));
            }
            Ok(values)
        }
    }

    deserializer.deserialize_seq(Domains)
}
