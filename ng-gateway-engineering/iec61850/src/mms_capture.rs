//! Record and replay the exact original MMS capture archive.

use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use std::{borrow::Cow, fmt};

/// Raw replies remain immutable source evidence; parsing never manufactures an XML nameplate.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Envelope<'a> {
    pub config_epoch: String,
    pub session_epoch: String,
    #[serde(borrow)]
    pub result: &'a RawValue,
}
#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase", deny_unknown_fields)]
pub enum Operation {
    NamedType {
        name: TypeName,
    },
    Directory {
        class: DirectoryClass,
        domain: Option<String>,
        continue_after: Option<String>,
    },
    VariableType {
        domain: String,
        item: String,
    },
    NamespaceRead {
        #[serde(deserialize_with = "bounded_read_variables")]
        variables: Vec<ReadVariable>,
    },
    HierarchyRead {
        #[serde(deserialize_with = "bounded_read_variables")]
        variables: Vec<ReadVariable>,
    },
    ConfigurationRead {
        #[serde(deserialize_with = "bounded_read_variables")]
        variables: Vec<ReadVariable>,
    },
    DataSetMembers {
        domain: String,
        item: String,
    },
    ReportType {
        domain: String,
        item: String,
    },
    ReportRead {
        domain: String,
        item: String,
        phase: ReadPhase,
    },
}

/// One exact passive FCD; positions correlate with the captured AccessResult list.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReadVariable {
    pub domain: String,
    pub item: String,
}

fn bounded_read_variables<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Vec<ReadVariable>, D::Error> {
    struct Variables;
    impl<'de> serde::de::Visitor<'de> for Variables {
        type Value = Vec<ReadVariable>;
        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("one to 32 exact EX FCD requests")
        }
        fn visit_seq<A: serde::de::SeqAccess<'de>>(
            self,
            mut sequence: A,
        ) -> Result<Self::Value, A::Error> {
            let mut variables = Vec::new();
            while let Some(variable) = sequence.next_element::<ReadVariable>()? {
                if variables.len() >= 32 || variable.domain.len() > 255 || variable.item.len() > 255
                {
                    return Err(serde::de::Error::custom(
                        "namespace request count or name bound",
                    ));
                }
                variables.try_reserve(1).map_err(serde::de::Error::custom)?;
                variables.push(variable);
            }
            if variables.is_empty() {
                return Err(serde::de::Error::custom("empty namespace request"));
            }
            Ok(variables)
        }
    }
    deserializer.deserialize_seq(Variables)
}

/// Persist the native named-type scope without delimiter-based identity aliases.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase", deny_unknown_fields)]
pub enum TypeName {
    Vmd { item: String },
    Domain { domain: String, item: String },
    Association { item: String },
}
impl TypeName {
    /// Borrow the original scope for protocol lookup and normalization.
    pub fn object(&self) -> ng_proto_iec61850::mms::codec::ObjectName<'_> {
        match self {
            Self::Vmd { item } => {
                ng_proto_iec61850::mms::codec::ObjectName::Vmd(Cow::Borrowed(item))
            }
            Self::Domain { domain, item } => ng_proto_iec61850::mms::codec::ObjectName::Domain {
                domain: Cow::Borrowed(domain),
                item: Cow::Borrowed(item),
            },
            Self::Association { item } => {
                ng_proto_iec61850::mms::codec::ObjectName::Association(Cow::Borrowed(item))
            }
        }
    }
    /// Logical retained name bytes, charged together with map and queue descriptors.
    pub fn name_bytes(&self) -> usize {
        match self {
            Self::Vmd { item } | Self::Association { item } => item.len(),
            Self::Domain { domain, item } => domain.len() + item.len(),
        }
    }
}
/// Complete RCB reads bracket every captured type and data-set member query.
#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ReadPhase {
    Before,
    After,
}
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum DirectoryClass {
    Domains,
    Variables,
    DataSets,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Record<'a> {
    pub operation: Operation,
    #[serde(borrow)]
    pub response: &'a RawValue,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Archive<'a, Source, Declarations> {
    pub source: Source,
    pub declarations: Declarations,
    #[serde(borrow)]
    pub records: Vec<Record<'a>>,
}
