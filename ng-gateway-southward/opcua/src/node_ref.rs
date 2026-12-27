//! Stable engineering node identities, independent of session namespace indexes.
//!
//! String encoding follows OPC UA Part 6 §5.1.12. Nonzero namespace indexes are
//! intentionally rejected at configuration conversion: their URI cannot be safely
//! inferred from a later connection to a potentially different namespace table.

use ng_gateway_models::{
    commissioning::opcua::{check_namespace, Namespace, Node},
    control::binding::ControlFootprint,
};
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
            Identifier::String(text) => text.value().as_ref().map_or(0, String::capacity),
            Identifier::ByteString(bytes) => bytes.value.as_ref().map_or(0, Vec::capacity),
        }
    }

    /// Bound the complete immutable node held by a passive observation.
    pub(crate) fn retained_bytes(&self) -> usize {
        self.namespace_uri
            .capacity()
            .saturating_add(self.identifier_bytes())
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

impl TryFrom<(&NodeId, &NamespaceMap)> for OpcUaNodeRef {
    type Error = DriverError;
    fn try_from((node, namespaces): (&NodeId, &NamespaceMap)) -> DriverResult<Self> {
        if node.is_null() {
            return Err(invalid("the null node is not a target"));
        }
        let uri = namespaces
            .iter()
            .find_map(|(uri, index)| (index == node.namespace).then_some(uri))
            .ok_or_else(|| invalid("server returned a node outside NamespaceArray"))?;
        validate_uri(uri)?;
        Ok(Self {
            namespace_uri: uri.into(),
            identifier: node.identifier.clone(),
        })
    }
}

impl FromStr for OpcUaNodeRef {
    type Err = DriverError;
    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let node = Node::try_from(value).map_err(|e| invalid(&e.to_string()))?;
        validate_uri(node.namespace())?;
        let identifier = Identifier::from_str(node.identifier())
            .map_err(|_| invalid("invalid typed node identifier"))?;
        Ok(Self {
            namespace_uri: node.namespace().to_owned(),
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
        Namespace(&self.namespace_uri).fmt(formatter)?;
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
    check_namespace(uri).map_err(|e| invalid(&e.to_string()))?;
    Url::parse(uri).map_err(|_| invalid("namespace identity must be an absolute URI"))?;
    Ok(())
}

fn invalid(reason: &str) -> DriverError {
    DriverError::ConfigurationError(format!("OPC UA node reference: {reason}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ng_gateway_models::commissioning::opcua::STANDARD_NAMESPACE_URI;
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
