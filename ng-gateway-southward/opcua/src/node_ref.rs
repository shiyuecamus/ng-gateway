//! Stable engineering node identities, independent of session namespace indexes.
//!
//! String encoding follows OPC UA Part 6 §5.1.12. Nonzero namespace indexes are
//! intentionally rejected at configuration conversion: their URI cannot be safely
//! inferred from a later connection to a potentially different namespace table.

use ng_gateway_models::control::binding::ControlFootprint;
use ng_gateway_runtime::admission::ByteBudget;
use ng_gateway_sdk::error::{DriverError, DriverResult};
use opcua_types::{
    array::{values::Values, Array},
    namespaces::NamespaceMap,
    Identifier, NodeId, StatusCode,
};
use serde::{Deserialize, Serialize};
use std::{
    fmt::{Display, Formatter, Result as FmtResult},
    str::FromStr,
};
use url::Url;

/// Namespace zero has this fixed identity in every conforming OPC UA server.
pub const STANDARD_NAMESPACE_URI: &str = "http://opcfoundation.org/UA/";

/// Persisted namespace URI and typed node identifier. Wire indexes are resolved
/// afresh for each session; they never form part of a physical exclusion key.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct OpcUaNodeRef {
    namespace_uri: String,
    identifier: Identifier,
}

impl OpcUaNodeRef {
    /// Variable backing cloned when the session resolves this identifier.
    pub(crate) fn identifier_bytes(&self) -> usize {
        match &self.identifier {
            Identifier::Numeric(_) | Identifier::Guid(_) => 0,
            Identifier::String(text) => text.as_ref().len(),
            Identifier::ByteString(bytes) => bytes.value.as_ref().map_or(0, Vec::len),
        }
    }

    /// Resolve the configured URI using this association's validated namespace map.
    pub(crate) fn resolve(&self, namespaces: &NamespaceMap) -> DriverResult<NodeId> {
        let namespace = namespaces.get_index(&self.namespace_uri).ok_or_else(|| {
            DriverError::ConfigurationError(format!(
                "Configured OPC UA namespace URI '{}' is absent from the current session",
                self.namespace_uri
            ))
        })?;
        Ok(NodeId::new(namespace, self.identifier.clone()))
    }

    /// Exact protocol object identity; attribute Value is the shared coordinate space.
    pub(crate) fn footprint(&self) -> DriverResult<ControlFootprint> {
        let key = serde_json::to_string(&(&self.namespace_uri, self.identifier.to_string()))
            .map_err(|error| DriverError::ConfigurationError(error.to_string()))?;
        Ok(ControlFootprint::Object {
            space: "opcua.value".into(),
            key,
        })
    }
}

impl FromStr for OpcUaNodeRef {
    type Err = DriverError;
    fn from_str(value: &str) -> Result<Self, Self::Err> {
        if value.chars().any(char::is_control) {
            return Err(invalid("NodeId must not contain control characters"));
        }
        let value = value.strip_prefix("svr=0;").unwrap_or(value);
        if value.starts_with("svr=") || value.starts_with("svu=") {
            return Err(invalid(
                "a point must reference this server, not another server index or URI",
            ));
        }
        let (namespace_uri, identifier_text) = if let Some(value) = value.strip_prefix("nsu=") {
            let (uri, identifier) = value
                .split_once(';')
                .ok_or_else(|| invalid("nsu=URI must be followed by a typed identifier"))?;
            (decode_uri(uri)?, identifier)
        } else if let Some(value) = value.strip_prefix("ns=") {
            let (index, identifier) = value
                .split_once(';')
                .ok_or_else(|| invalid("malformed namespace index"))?;
            if index.parse::<u16>().ok() != Some(0) {
                return Err(invalid("nonzero ns=N is session-local; engineering must verify and persist nsu=NamespaceURI before activation"));
            }
            (STANDARD_NAMESPACE_URI.to_string(), identifier)
        } else {
            (STANDARD_NAMESPACE_URI.to_string(), value)
        };
        validate_uri(&namespace_uri)?;
        // The native Identifier parser slices at byte two; guard UTF-8 boundaries first.
        if !matches!(identifier_text.get(..2), Some("i=" | "s=" | "g=" | "b=")) {
            return Err(invalid("expected i=, s=, g= or b= identifier"));
        }
        let identifier = Identifier::from_str(identifier_text)
            .map_err(|_| invalid("invalid typed node identifier"))?;
        if namespace_uri == STANDARD_NAMESPACE_URI && NodeId::new(0, identifier.clone()).is_null() {
            return Err(invalid("the null NodeId is not a target"));
        }
        Ok(Self {
            namespace_uri,
            identifier,
        })
    }
}

impl TryFrom<String> for OpcUaNodeRef {
    type Error = DriverError;
    fn try_from(value: String) -> Result<Self, Self::Error> {
        value.parse()
    }
}
impl From<OpcUaNodeRef> for String {
    fn from(value: OpcUaNodeRef) -> Self {
        value.to_string()
    }
}
impl Display for OpcUaNodeRef {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> FmtResult {
        if self.namespace_uri != STANDARD_NAMESPACE_URI {
            formatter.write_str("nsu=")?;
            for byte in self.namespace_uri.bytes() {
                match byte {
                    b'%' => formatter.write_str("%25")?,
                    b';' => formatter.write_str("%3B")?,
                    _ => write!(formatter, "{}", char::from(byte))?,
                }
            }
            formatter.write_str(";")?;
        }
        self.identifier.fmt(formatter)
    }
}

/// Apply the product URI profile after native NamespaceArray validation.
pub(crate) fn namespace_map(array: &Array, budget: &ByteBudget) -> DriverResult<NamespaceMap> {
    let Values::String(values) = array.values() else {
        return Err(invalid("NamespaceArray is not a String array"));
    };
    for uri in values {
        validate_uri(uri.as_ref())?;
    }
    NamespaceMap::from_array(array, budget).map_err(|error| match error.status() {
        StatusCode::BadEncodingLimitsExceeded | StatusCode::BadOutOfMemory => {
            DriverError::ResourceExhausted {
                resource: "OPC UA namespace snapshot".into(),
            }
        }
        _ => invalid(&error.to_string()),
    })
}

fn validate_uri(uri: &str) -> DriverResult<()> {
    if !uri.is_ascii()
        || uri.is_empty()
        || uri
            .bytes()
            .any(|byte| byte.is_ascii_whitespace() || byte.is_ascii_control())
        || Url::parse(uri).is_err()
    {
        return Err(invalid(
            "namespace identity must be a nonempty absolute URI",
        ));
    }
    // Validate URI escapes without normalizing the identity string received from engineering.
    let bytes = uri.as_bytes();
    let mut offset = 0;
    while offset < bytes.len() {
        if bytes[offset] == b'%' {
            if !bytes
                .get(offset + 1..offset + 3)
                .is_some_and(|pair| pair.iter().all(u8::is_ascii_hexdigit))
            {
                return Err(invalid("namespace URI has an invalid percent escape"));
            }
            offset += 3;
        } else {
            offset += 1;
        }
    }
    Ok(())
}
fn decode_uri(value: &str) -> DriverResult<String> {
    let bytes = value.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut offset = 0;
    while offset < bytes.len() {
        if bytes[offset] == b'%' {
            let pair = bytes
                .get(offset + 1..offset + 3)
                .ok_or_else(|| invalid("incomplete namespace URI escape"))?;
            let high = char::from(pair[0])
                .to_digit(16)
                .ok_or_else(|| invalid("invalid namespace URI escape"))?;
            let low = char::from(pair[1])
                .to_digit(16)
                .ok_or_else(|| invalid("invalid namespace URI escape"))?;
            decoded.push(
                u8::try_from((high << 4) | low)
                    .map_err(|_| invalid("invalid namespace URI octet"))?,
            );
            offset += 3;
        } else {
            decoded.push(bytes[offset]);
            offset += 1;
        }
    }
    String::from_utf8(decoded).map_err(|_| invalid("namespace URI escape is not UTF-8"))
}
fn invalid(reason: &str) -> DriverError {
    DriverError::ConfigurationError(format!("OPC UA node reference: {reason}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn persisted_uri_survives_reindexing_without_rebinding_to_another_namespace() -> DriverResult<()>
    {
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(1024 * 1024).expect("test quota total"))
                .expect("test budget admission")
        };
        let reference: OpcUaNodeRef = "nsu=urn:factory:line-a;s=Setpoint".parse()?;
        let map = namespace_map(
            &Array::from(vec![
                STANDARD_NAMESPACE_URI,
                "urn:server",
                "urn:factory:line-a",
            ]),
            &budget,
        )?;
        let changed = namespace_map(
            &Array::from(vec![
                STANDARD_NAMESPACE_URI,
                "urn:server",
                "urn:factory:line-b",
                "urn:factory:line-a",
            ]),
            &budget,
        )?;
        assert_eq!(reference.resolve(&map)?.namespace, 2);
        assert_eq!(reference.resolve(&changed)?.namespace, 3);
        assert_eq!(
            reference.footprint()?,
            "nsu=urn:factory:line-a;s=Setpoint"
                .parse::<OpcUaNodeRef>()?
                .footprint()?
        );
        let missing = namespace_map(
            &Array::from(vec![STANDARD_NAMESPACE_URI, "urn:factory:line-b"]),
            &budget,
        )?;
        assert!(matches!(
            reference.resolve(&missing),
            Err(DriverError::ConfigurationError(_))
        ));
        assert!(matches!(
            "ns=2;s=Setpoint".parse::<OpcUaNodeRef>(),
            Err(DriverError::ConfigurationError(_))
        ));
        Ok(())
    }
    #[test]
    fn string_encoding_is_canonical_and_malformed_metadata_is_rejected() -> DriverResult<()> {
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(1024 * 1024).expect("test quota total"))
                .expect("test budget admission")
        };
        let value: OpcUaNodeRef = "nsu=urn:factory:line%3ba;i=0007".parse()?;
        assert_eq!(value.to_string(), "nsu=urn:factory:line%3Ba;i=7");
        assert_eq!("ns=0;i=13".parse::<OpcUaNodeRef>()?.to_string(), "i=13");
        for invalid in [
            "水=i",
            "nsu=;i=1",
            "nsu=urn:broken%;i=1",
            "svr=1;nsu=urn:a;i=1",
            "i=0",
            "s=bad\n",
        ] {
            assert!(matches!(
                invalid.parse::<OpcUaNodeRef>(),
                Err(DriverError::ConfigurationError(_))
            ));
        }
        assert!(matches!(
            namespace_map(
                &Array::from(vec![STANDARD_NAMESPACE_URI, "urn:x", "urn:x"]),
                &budget
            ),
            Err(DriverError::ConfigurationError(_))
        ));
        Ok(())
    }

    /// Resource refusal is transient admission failure, not malformed engineering configuration.
    #[test]
    fn namespace_profile_preserves_resource_exhaustion_semantics() {
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(0).expect("test quota total"))
                .expect("test budget admission")
        };
        let array = Array::from(vec![STANDARD_NAMESPACE_URI, "urn:valid"]);
        assert!(matches!(
            namespace_map(&array, &budget),
            Err(DriverError::ResourceExhausted { .. })
        ));
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
    }
}
