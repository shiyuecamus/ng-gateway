//! Host-owned live capture; every response belongs to one runtime binding and association.

use bytes::Bytes;
use chrono::Utc;
use ng_gateway_error::{engineering::EngineeringError, NGError, NGResult};
use ng_gateway_models::{
    authentication::AuthenticatedPrincipal,
    domain::{
        capability::{Capabilities, CapabilityBinding, CapabilityTarget},
        configuration::ConfigurationRevision,
        engineering::AssetSource,
        ied_contract::CapturedDeclarations,
    },
};
use ng_gateway_sdk::engineering::CapturedDeclarationProvenance;
use ng_proto_iec61850::engineering::directory::Name as VariableName;
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use sha2::{Digest, Sha256};
use std::{borrow::Cow, collections::BTreeSet, fmt, time::Instant};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

pub(super) const DIRECTORY: &str = "ng:southward:iec61850:mms:directory";
pub(super) const TYPE: &str = "ng:southward:iec61850:mms:variable-type";
pub(super) const NAMED_TYPE: &str = "ng:southward:iec61850:mms:named-type";
pub(super) const MEMBERS: &str = "ng:southward:iec61850:mms:data-set-members";
pub(super) const REPORT: &str = "ng:southward:iec61850:mms:report-control-read";
pub(super) const READ: &str = "ng:southward:iec61850:mms:passive-read";

/// Raw replies remain immutable source evidence; parsing never manufactures an XML nameplate.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Envelope<'a> {
    pub config_epoch: String,
    pub session_epoch: String,
    #[serde(borrow)]
    pub result: &'a RawValue,
}
#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase", deny_unknown_fields)]
enum DirectoryResult {
    Directory {
        #[serde(deserialize_with = "bounded_names")]
        names: Vec<String>,
        more_follows: bool,
        continue_after: Option<String>,
    },
}
fn bounded_names<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Vec<String>, D::Error> {
    struct Names;
    impl<'de> serde::de::Visitor<'de> for Names {
        type Value = Vec<String>;
        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("bounded native directory names")
        }
        fn visit_seq<A: serde::de::SeqAccess<'de>>(
            self,
            mut sequence: A,
        ) -> Result<Self::Value, A::Error> {
            let mut names = Vec::new();
            while let Some(name) = sequence.next_element::<String>()? {
                if names.len() >= 65536 || name.is_empty() || name.len() > 255 {
                    return Err(serde::de::Error::custom(
                        "directory name count or bytes exceed the native bound",
                    ));
                }
                names.try_reserve(1).map_err(serde::de::Error::custom)?;
                names.push(name);
            }
            Ok(names)
        }
    }
    deserializer.deserialize_seq(Names)
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase", deny_unknown_fields)]
pub(super) enum Operation {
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
pub(super) struct ReadVariable {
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
pub(super) enum TypeName {
    Vmd { item: String },
    Domain { domain: String, item: String },
    Association { item: String },
}
impl TypeName {
    /// Borrow the original scope for protocol lookup and normalization.
    pub(super) fn object(&self) -> ng_proto_iec61850::mms::codec::ObjectName<'_> {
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
    fn name_bytes(&self) -> usize {
        match self {
            Self::Vmd { item } | Self::Association { item } => item.len(),
            Self::Domain { domain, item } => domain.len() + item.len(),
        }
    }
}
/// Complete RCB reads bracket every captured type and data-set member query.
#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) enum ReadPhase {
    Before,
    After,
}
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) enum DirectoryClass {
    Domains,
    Variables,
    DataSets,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Record<'a> {
    pub operation: Operation,
    #[serde(borrow)]
    pub response: &'a RawValue,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Archive<'a> {
    pub source: AssetSource,
    pub declarations: CapturedDeclarations,
    #[serde(borrow)]
    pub records: Vec<Record<'a>>,
}

/// A host adapter pins the exact canonical documentary snapshot without enlarging catalog metadata.
pub(super) struct DeclarationFacts<'a>(pub &'a CapturedDeclarations);

impl TryFrom<DeclarationFacts<'_>> for CapturedDeclarationProvenance {
    type Error = EngineeringError;
    fn try_from(facts: DeclarationFacts<'_>) -> Result<Self, Self::Error> {
        Ok(match facts.0 {
            CapturedDeclarations::Unrecorded {} => Self::Unrecorded {},
            CapturedDeclarations::Published { .. } => {
                let bytes = serde_json::to_vec(facts.0)
                    .map_err(|error| EngineeringError::Task(error.to_string()))?;
                Self::Published {
                    snapshot_digest: ng_gateway_sdk::engineering::AssetDigest::from(
                        <[u8; 32]>::from(Sha256::digest(bytes)),
                    ),
                }
            }
        })
    }
}

struct Builder {
    bytes: Vec<u8>,
    maximum: usize,
    first: bool,
    generation: Option<(String, String)>,
    index_bytes: usize,
}
impl Builder {
    fn new(maximum: usize) -> NGResult<Self> {
        if maximum < 4096 {
            return Err(EngineeringError::Capacity("observed source bytes").into());
        }
        Ok(Self {
            bytes: b"{\"records\":[".to_vec(),
            maximum,
            first: true,
            generation: None,
            index_bytes: 0,
        })
    }
    fn index(&mut self, bytes: usize) -> NGResult<()> {
        self.index_bytes = self
            .index_bytes
            .checked_add(bytes)
            .filter(|size| *size <= self.maximum)
            .ok_or(EngineeringError::Capacity("capture directory indices"))?;
        Ok(())
    }
    fn append(&mut self, bytes: &[u8]) -> NGResult<()> {
        let size = self
            .bytes
            .len()
            .checked_add(bytes.len())
            .filter(|size| *size <= self.maximum)
            .ok_or(EngineeringError::Capacity("observed source bytes"))?;
        if size > self.bytes.capacity() {
            let capacity = size
                .max(self.bytes.capacity().saturating_mul(2))
                .min(self.maximum);
            self.bytes
                .try_reserve_exact(capacity - self.bytes.len())
                .map_err(|_| EngineeringError::Capacity("observed source allocation"))?;
        }
        self.bytes.extend_from_slice(bytes);
        Ok(())
    }
    fn record(&mut self, operation: &impl Serialize, response: &[u8]) -> NGResult<()> {
        let envelope: Envelope<'_> = serde_json::from_slice(response)?;
        for epoch in [&envelope.config_epoch, &envelope.session_epoch] {
            if !epoch
                .parse::<u64>()
                .is_ok_and(|value| value > 0 && value.to_string() == *epoch)
            {
                return Err(
                    EngineeringError::Integrity("invalid observed association generation").into(),
                );
            }
        }
        let generation = (envelope.config_epoch, envelope.session_epoch);
        if self
            .generation
            .as_ref()
            .is_some_and(|old| old != &generation)
        {
            return Err(NGError::ConfigurationConflict(
                "association changed during engineering capture".into(),
            ));
        }
        self.generation.get_or_insert(generation);
        if !self.first {
            self.append(b",")?;
        }
        self.first = false;
        self.append(b"{\"operation\":")?;
        let encoded = serde_json::to_vec(operation)?;
        self.append(&encoded)?;
        self.append(b",\"response\":")?;
        self.append(response)?;
        self.append(b"}")
    }
    fn finish(
        mut self,
        source: &AssetSource,
        declarations: &CapturedDeclarations,
    ) -> NGResult<Bytes> {
        self.append(b"],\"source\":")?;
        self.append(&serde_json::to_vec(source)?)?;
        self.append(b",\"declarations\":")?;
        self.append(&serde_json::to_vec(declarations)?)?;
        self.append(b"}")?;
        Ok(Bytes::from(self.bytes))
    }
}

pub(super) struct CaptureJob {
    pub channel_id: i32,
    pub revision: ConfigurationRevision,
    pub domains: Vec<String>,
    pub principal: AuthenticatedPrincipal,
    pub declarations: CapturedDeclarations,
}
pub(super) struct CapturedSource {
    pub original: Bytes,
    pub metadata: AssetSource,
    pub declarations: CapturedDeclarations,
    pub binding: Box<dyn CapabilityBinding>,
}
/// Capture explicit domains with complete directory pagination and a single total deadline.
pub(super) async fn capture(
    capabilities: &dyn Capabilities,
    job: CaptureJob,
    maximum: usize,
    deadline: Instant,
    cancelled: CancellationToken,
) -> NGResult<CapturedSource> {
    let CaptureJob {
        channel_id,
        revision,
        domains,
        principal,
        declarations,
    } = job;
    declarations.validate(channel_id, revision)?;
    if domains.is_empty() || domains.len() > 256 || domains.iter().any(|domain| !identifier(domain))
    {
        return Err(EngineeringError::InvalidInput(
            "capture requires one to 256 exact domains".into(),
        )
        .into());
    }
    let count = domains.len();
    let selected: BTreeSet<_> = domains.into_iter().collect();
    if selected.len() != count {
        return Err(EngineeringError::InvalidInput("capture domain is repeated".into()).into());
    }
    let binding = capabilities
        .bind(
            CapabilityTarget::Channel(channel_id),
            vec![
                DIRECTORY.into(),
                TYPE.into(),
                NAMED_TYPE.into(),
                MEMBERS.into(),
                REPORT.into(),
                READ.into(),
            ],
            revision,
            principal,
            deadline,
            cancelled,
        )
        .await?;
    let started_at = Utc::now();
    let mut builder = Builder::new(maximum)?;
    // Documentary snapshot storage is admitted with all retained capture indices.
    builder.index(serde_json::to_vec(&declarations)?.len().saturating_mul(2))?;
    let mut discovered = BTreeSet::new();
    let mut roots = BTreeSet::new();
    let mut data_sets = BTreeSet::new();
    let mut reports = BTreeSet::new();
    let mut named_types = BTreeSet::new();
    for (class, domain) in
        std::iter::once((DirectoryClass::Domains, None)).chain(selected.iter().flat_map(|domain| {
            [
                (DirectoryClass::Variables, Some(domain.as_str())),
                (DirectoryClass::DataSets, Some(domain.as_str())),
            ]
        }))
    {
        if let Some(domain) = domain {
            if !discovered.contains(domain) {
                return Err(EngineeringError::InvalidInput(
                    "selected domain was not discovered".into(),
                )
                .into());
            }
        }
        let mut continuation: Option<String> = None;
        let mut seen = BTreeSet::new();
        loop {
            let request = if let Some(domain) = domain {
                let class = match class {
                    DirectoryClass::Variables => "variables",
                    DirectoryClass::DataSets => "dataSets",
                    DirectoryClass::Domains => {
                        return Err(EngineeringError::Integrity(
                            "domain directory has a domain scope",
                        )
                        .into())
                    }
                };
                serde_json::json!({"class":class,"domain":domain,"continue_after":continuation})
            } else {
                serde_json::json!({"class":"domains","continue_after":continuation})
            };
            let response = binding
                .admit(DIRECTORY.into())
                .await?
                .execute(Bytes::from(serde_json::to_vec(&request)?))
                .await?;
            let envelope: Envelope<'_> = serde_json::from_slice(response.as_ref())?;
            let result: DirectoryResult =
                serde_json::from_str(envelope.result.get()).map_err(|_| {
                    EngineeringError::InvalidInput(
                        "IED did not return the requested directory".into(),
                    )
                })?;
            let DirectoryResult::Directory {
                names,
                more_follows,
                continue_after,
            } = result;
            builder.record(
                &Operation::Directory {
                    class,
                    domain: domain.map(str::to_owned),
                    continue_after: continuation.clone(),
                },
                response.as_ref(),
            )?;
            drop(response);
            if names.len() > 65536
                || seen
                    .len()
                    .checked_add(names.len())
                    .is_none_or(|count| count > 65536)
            {
                return Err(EngineeringError::Capacity("observed directory names").into());
            }
            for name in &names {
                builder.index(name.len() + std::mem::size_of::<String>() * 4)?;
                if name.is_empty() || name.len() > 255 || !seen.insert(name.clone()) {
                    return Err(EngineeringError::InvalidInput(
                        "directory repeats or exceeds a native identifier".into(),
                    )
                    .into());
                }
                if let Some(domain) = domain {
                    if matches!(class, DirectoryClass::DataSets) {
                        let mut parts = name.split('$');
                        let node = parts.next().filter(|part| identifier(part));
                        let set = parts.next().filter(|part| identifier(part));
                        if node.is_none() || set.is_none() || parts.next().is_some() {
                            return Err(EngineeringError::InvalidInput(
                                "data set is not an exact LN-scoped native list".into(),
                            )
                            .into());
                        }
                        if data_sets.len() >= 65536 {
                            return Err(EngineeringError::Capacity("observed data sets").into());
                        }
                        builder.index(
                            domain.len() + name.len() + std::mem::size_of::<(String, String)>() * 4,
                        )?;
                        data_sets.insert((domain.to_owned(), name.clone()));
                        continue;
                    }
                    let parts = name.split('$').collect::<Vec<_>>();
                    if let [node, fc, object, ..] = parts.as_slice() {
                        if matches!(*fc, "RP" | "BR") && identifier(node) && identifier(object) {
                            let item = format!("{node}${fc}${object}");
                            if !reports.contains(&(domain.to_owned(), item.clone())) {
                                if reports.len() >= 65536 {
                                    return Err(EngineeringError::Capacity("observed RCBs").into());
                                }
                                builder.index(
                                    domain.len()
                                        + item.len()
                                        + std::mem::size_of::<(String, String)>() * 4,
                                )?;
                                reports.insert((domain.to_owned(), item));
                            }
                        }
                    }
                    if let VariableName::Fcd(root) = VariableName::try_from(name.as_str())
                        .map_err(|error| EngineeringError::InvalidInput(error.to_string()))?
                    {
                        if roots.len() >= 65536 {
                            return Err(EngineeringError::Capacity("observed FCDs").into());
                        }
                        builder.index(
                            domain.len()
                                + root.logical_node.len()
                                + 2
                                + root.object.len()
                                + std::mem::size_of::<(String, String)>() * 4,
                        )?;
                        roots.insert((
                            domain.to_owned(),
                            format!(
                                "{}${}${}",
                                root.logical_node, root.functional_constraint, root.object
                            ),
                        ));
                    }
                } else {
                    if !identifier(name) {
                        return Err(EngineeringError::InvalidInput(
                            "discovered domain is not a native identifier".into(),
                        )
                        .into());
                    }
                    discovered.insert(name.clone());
                }
            }
            if !more_follows {
                if continue_after.is_some() {
                    return Err(EngineeringError::InvalidInput(
                        "completed directory retains a continuation".into(),
                    )
                    .into());
                }
                break;
            }
            if continue_after.is_none()
                || continue_after.as_ref() != names.last()
                || continue_after == continuation
            {
                return Err(EngineeringError::InvalidInput(
                    "directory continuation did not advance".into(),
                )
                .into());
            }
            continuation = continue_after;
        }
    }
    for (domain, item) in &reports {
        let payload = Bytes::from(serde_json::to_vec(
            &serde_json::json!({"domain":domain,"item":item}),
        )?);
        let response = binding
            .admit(TYPE.into())
            .await?
            .execute(payload.clone())
            .await?;
        builder.record(
            &Operation::ReportType {
                domain: domain.clone(),
                item: item.clone(),
            },
            response.as_ref(),
        )?;
        for name in super::observed::named_references(response.as_ref(), maximum)? {
            if !named_types.contains(&name) {
                builder.index(name.name_bytes() + std::mem::size_of::<TypeName>() * 4)?;
                named_types.insert(name);
            }
        }
        drop(response);
        let response = binding.admit(REPORT.into()).await?.execute(payload).await?;
        builder.record(
            &Operation::ReportRead {
                domain: domain.clone(),
                item: item.clone(),
                phase: ReadPhase::Before,
            },
            response.as_ref(),
        )?;
        drop(response);
    }
    let mut namespace_reads = Vec::new();
    let mut hierarchy_reads = Vec::new();
    let mut configuration_reads = Vec::new();
    for (domain, item) in roots {
        let payload = Bytes::from(serde_json::to_vec(
            &serde_json::json!({"domain":domain,"item":item}),
        )?);
        let response = binding.admit(TYPE.into()).await?.execute(payload).await?;
        if item.split('$').nth(1) == Some("EX") {
            builder.index(domain.len() + item.len() + std::mem::size_of::<ReadVariable>() * 2)?;
            namespace_reads
                .try_reserve(1)
                .map_err(|_| EngineeringError::Capacity("namespace read descriptors"))?;
            namespace_reads.push(ReadVariable {
                domain: domain.clone(),
                item: item.clone(),
            });
        } else if item == "LLN0$SP$GrRef" {
            builder.index(domain.len() + item.len() + std::mem::size_of::<ReadVariable>() * 2)?;
            hierarchy_reads
                .try_reserve(1)
                .map_err(|_| EngineeringError::Capacity("hierarchy read descriptors"))?;
            hierarchy_reads.push(ReadVariable {
                domain: domain.clone(),
                item: item.clone(),
            });
        } else if item.split('$').nth(1) == Some("CF") {
            builder.index(domain.len() + item.len() + std::mem::size_of::<ReadVariable>() * 2)?;
            configuration_reads
                .try_reserve(1)
                .map_err(|_| EngineeringError::Capacity("configuration read descriptors"))?;
            configuration_reads.push(ReadVariable {
                domain: domain.clone(),
                item: item.clone(),
            });
        }
        builder.record(&Operation::VariableType { domain, item }, response.as_ref())?;
        for name in super::observed::named_references(response.as_ref(), maximum)? {
            if !named_types.contains(&name) {
                builder.index(name.name_bytes() + std::mem::size_of::<TypeName>() * 4)?;
                named_types.insert(name);
            }
        }
        drop(response);
    }
    for (domain, item) in data_sets {
        let payload = Bytes::from(serde_json::to_vec(
            &serde_json::json!({"domain":domain,"item":item}),
        )?);
        let response = binding
            .admit(MEMBERS.into())
            .await?
            .execute(payload)
            .await?;
        builder.record(
            &Operation::DataSetMembers { domain, item },
            response.as_ref(),
        )?;
        drop(response);
    }
    let mut fetched = BTreeSet::new();
    while let Some(name) = named_types.pop_first() {
        if fetched.contains(&name) {
            continue;
        }
        let payload = Bytes::from(serde_json::to_vec(&name)?);
        let response = binding
            .admit(NAMED_TYPE.into())
            .await?
            .execute(payload)
            .await?;
        builder.record(
            &Operation::NamedType { name: name.clone() },
            response.as_ref(),
        )?;
        fetched.insert(name);
        for dependency in super::observed::named_references(response.as_ref(), maximum)? {
            if !fetched.contains(&dependency) && !named_types.contains(&dependency) {
                builder.index(dependency.name_bytes() + std::mem::size_of::<TypeName>() * 4)?;
                named_types.insert(dependency);
            }
        }
        drop(response);
    }
    for (kind, reads) in [
        ("namespaceRead", &namespace_reads),
        ("hierarchyRead", &hierarchy_reads),
        ("configurationRead", &configuration_reads),
    ] {
        let mut read_offset = 0;
        while read_offset < reads.len() {
            let invocation = binding.admit(READ.into()).await?;
            let mut read_end = read_offset.saturating_add(32).min(reads.len());
            let (variables, payload) = loop {
                let variables = &reads[read_offset..read_end];
                let payload = Bytes::from(serde_json::to_vec(&serde_json::json!({
                    "variables": variables,
                }))?);
                if payload.len() <= invocation.max_request_bytes() {
                    break (variables, payload);
                }
                if read_end == read_offset + 1 {
                    return Err(EngineeringError::Capacity(
                        "one namespace read exceeds request bytes",
                    )
                    .into());
                }
                read_end -= 1;
            };
            let response = invocation.execute(payload).await?;
            // Serialize the exact request list without cloning its retained descriptors.
            builder.record(
                &serde_json::json!({"kind": kind, "variables": variables}),
                response.as_ref(),
            )?;
            drop(response);
            read_offset = read_end;
        }
    }
    for (domain, item) in reports {
        let payload = Bytes::from(serde_json::to_vec(
            &serde_json::json!({"domain":domain,"item":item}),
        )?);
        let response = binding.admit(REPORT.into()).await?.execute(payload).await?;
        builder.record(
            &Operation::ReportRead {
                domain,
                item,
                phase: ReadPhase::After,
            },
            response.as_ref(),
        )?;
        drop(response);
    }
    binding.verify().await?;
    let (configuration_epoch, association_epoch) =
        builder
            .generation
            .as_ref()
            .cloned()
            .ok_or(EngineeringError::Integrity(
                "capture has no association evidence",
            ))?;
    let source = AssetSource::Mms {
        channel_id,
        configuration_revision: revision,
        capture_id: Uuid::new_v4(),
        configuration_epoch,
        association_epoch,
        started_at,
        completed_at: Utc::now(),
        declarations: CapturedDeclarationProvenance::try_from(DeclarationFacts(&declarations))?,
    };
    source.validate()?;
    let bytes = builder.finish(&source, &declarations)?;
    binding.verify().await?;
    Ok(CapturedSource {
        original: bytes,
        metadata: source,
        declarations,
        binding,
    })
}
fn identifier(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 255
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

#[cfg(test)]
mod tests {
    use super::{
        capture, Archive, CaptureJob, Operation, ReadPhase, DIRECTORY, MEMBERS, REPORT, TYPE,
    };
    use async_trait::async_trait;
    use bytes::Bytes;
    use ng_gateway_error::{NGError, NGResult};
    use ng_gateway_models::{
        authentication::{AuthenticatedPrincipal, AuthenticationAuthority, AuthorizationDecision},
        domain::{
            capability::{
                Capabilities, CapabilityBinding, CapabilityInvocation, CapabilityPublication,
                CapabilityResult, CapabilityTarget, Observation, ObservationPublication,
            },
            configuration::ConfigurationRevision,
        },
    };
    use serde_json::json;
    use std::{
        error::Error,
        sync::{
            atomic::{AtomicUsize, Ordering},
            Arc, Mutex,
        },
        time::{Duration, Instant},
    };
    use tokio_util::sync::CancellationToken;

    struct Script {
        replies: Vec<Bytes>,
        calls: AtomicUsize,
        requests: Mutex<Vec<(String, Bytes)>>,
        request_bytes: usize,
    }
    struct FixtureCapabilities(Arc<Script>);
    struct Binding {
        script: Arc<Script>,
        deadline: Instant,
        cancelled: CancellationToken,
    }
    struct FixtureReservation(ng_gateway_runtime::admission::ByteBudget);
    impl ng_gateway_sdk::capability::ResponseReservation for FixtureReservation {
        fn response_limit(&self) -> usize {
            8 * 1024 * 1024
        }
        fn allocation_budget(&self) -> &ng_gateway_runtime::admission::ByteBudget {
            &self.0
        }
        fn reserve_response(
            &self,
            size: usize,
        ) -> Result<ng_gateway_runtime::admission::ByteLease, ng_gateway_sdk::capability::Error>
        {
            self.0
                .reserve(size)
                .ok_or(ng_gateway_sdk::capability::Error::ResourceExhausted {
                    resource: "capture fixture response",
                })
        }
    }
    struct FixturePublication(ng_gateway_sdk::capability::Context, CancellationToken);
    #[async_trait]
    impl ObservationPublication for FixturePublication {
        /// This parsing-only fixture has no host executor and refuses native submission.
        fn spawn_blocking(
            self: Arc<Self>,
            _work: ng_gateway_runtime::admission::blocking::BlockingWork,
        ) -> ng_gateway_error::NGResult<
            ng_gateway_runtime::admission::future::AdmittedFuture<
                'static,
                ng_gateway_error::NGResult<()>,
            >,
        > {
            Err(ng_gateway_error::NGError::ServiceUnavailable)
        }

        fn context(&self) -> &ng_gateway_sdk::capability::Context {
            &self.0
        }
        fn check(&self) -> NGResult<()> {
            if self.1.is_cancelled() {
                return Err(NGError::ServiceUnavailable);
            }
            self.0.check().map_err(Into::into)
        }
        async fn verify(&self) -> NGResult<()> {
            self.check()
        }
        fn revoked(
            self: Arc<Self>,
        ) -> ng_gateway_error::NGResult<
            ng_gateway_runtime::admission::future::AdmittedFuture<'static, ()>,
        > {
            let budget = self.context().allocation_budget().clone();
            ng_gateway_runtime::admission::future::AdmittedFuture::new(
                &budget,
                move || async move {
                    tokio::select! {
                        _ = self.context().cancellation().cancelled() => {},
                        _ = self.1.cancelled() => {},
                    }
                },
            )
            .ok_or_else(|| {
                ng_gateway_error::NGError::ResourceExhausted("publication revocation future".into())
            })
        }
    }
    impl CapabilityPublication for FixturePublication {
        fn configuration_revision(&self) -> u64 {
            1
        }
    }
    struct Invocation {
        script: Arc<Script>,
        deadline: Instant,
        cancelled: CancellationToken,
        id: String,
    }
    #[async_trait]
    impl CapabilityInvocation for Invocation {
        fn max_request_bytes(&self) -> usize {
            self.script.request_bytes
        }
        fn deadline(&self) -> Instant {
            self.deadline
        }
        async fn execute(self: Box<Self>, payload: Bytes) -> NGResult<CapabilityResult> {
            if self.cancelled.is_cancelled() || Instant::now() >= self.deadline {
                return Err(NGError::ServiceUnavailable);
            }
            let index = self.script.calls.fetch_add(1, Ordering::AcqRel);
            self.script
                .requests
                .lock()
                .map_err(|_| NGError::ServiceUnavailable)?
                .push((self.id, payload));
            let payload = self
                .script
                .replies
                .get(index)
                .ok_or(NGError::ServiceUnavailable)?;
            let budget = {
                let root = ng_gateway_runtime::admission::ByteBudget::control_bytes()
                    .expect("test root layout");
                ng_gateway_runtime::admission::ByteBudget::try_new(
                    root.checked_add(16 * 1024 * 1024)
                        .expect("test quota total"),
                )
                .expect("test budget admission")
            };
            let context = ng_gateway_sdk::capability::Context::new(
                self.deadline,
                ng_gateway_runtime::cancellation::Authority::new(budget.clone())
                    .map_err(ng_gateway_sdk::capability::Error::from)?,
                Arc::new(FixtureReservation(budget)),
            )?;
            let raw: &serde_json::value::RawValue = serde_json::from_slice(payload)?;
            let reply = context.respond(raw)?;
            let publication = Arc::new(FixturePublication(context, self.cancelled.clone()));
            publication.check()?;
            CapabilityResult::new(reply, publication)
        }
    }
    #[async_trait]
    impl CapabilityBinding for Binding {
        fn configuration_revision(&self) -> u64 {
            1
        }
        fn check_runtime(&self) -> NGResult<()> {
            if self.cancelled.is_cancelled() || Instant::now() >= self.deadline {
                return Err(NGError::ServiceUnavailable);
            }
            Ok(())
        }
        async fn verify(&self) -> NGResult<AuthorizationDecision> {
            self.check_runtime()?;
            Ok(AuthorizationDecision {
                allowed: true,
                credential_generation: 1,
                policy_revision: 1,
            })
        }
        async fn admit(&self, id: String) -> NGResult<Box<dyn CapabilityInvocation>> {
            if ![
                DIRECTORY,
                TYPE,
                MEMBERS,
                REPORT,
                super::NAMED_TYPE,
                super::READ,
            ]
            .contains(&id.as_str())
            {
                return Err(NGError::ServiceUnavailable);
            }
            self.check_runtime()?;
            Ok(Box::new(Invocation {
                script: Arc::clone(&self.script),
                deadline: self.deadline,
                cancelled: self.cancelled.clone(),
                id,
            }))
        }
    }
    #[async_trait]
    impl Capabilities for FixtureCapabilities {
        async fn admit_certificate_preview(
            &self,
            _: Observation,
        ) -> NGResult<Arc<dyn ObservationPublication>> {
            Err(NGError::ServiceUnavailable)
        }
        async fn inventory(
            &self,
            _: CapabilityTarget,
            _: Observation,
        ) -> NGResult<CapabilityResult> {
            Err(NGError::ServiceUnavailable)
        }
        async fn admit(
            &self,
            _: CapabilityTarget,
            _: String,
            _: ConfigurationRevision,
            _: Observation,
        ) -> NGResult<Box<dyn CapabilityInvocation>> {
            Err(NGError::ServiceUnavailable)
        }
        async fn bind(
            &self,
            _: CapabilityTarget,
            _: Vec<String>,
            _: ConfigurationRevision,
            _: AuthenticatedPrincipal,
            deadline: Instant,
            cancelled: CancellationToken,
        ) -> NGResult<Box<dyn CapabilityBinding>> {
            Ok(Box::new(Binding {
                script: Arc::clone(&self.0),
                deadline,
                cancelled,
            }))
        }
    }
    fn page(
        names: Vec<&str>,
        more: bool,
        cursor: Option<&str>,
        epoch: &str,
    ) -> Result<Bytes, Box<dyn Error>> {
        Ok(Bytes::from(serde_json::to_vec(
            &json!({"config_epoch":"1","session_epoch":epoch,"result":{"kind":"directory","names":names,"more_follows":more,"continue_after":cursor}}),
        )?))
    }

    #[tokio::test]
    async fn captured_named_type_closure_replays_exact_scopes_and_rejects_missing_or_cyclic_definitions(
    ) -> Result<(), Box<dyn Error>> {
        let auth = crate::auth::tests::Fixture::new().await?;
        let principal = auth.ready().await?;
        let reply = |kind: &str,
                     specification: serde_json::Value|
         -> Result<Bytes, Box<dyn Error>> {
            Ok(Bytes::from(serde_json::to_vec(
                &json!({"config_epoch":"1","session_epoch":"1","result":{"kind":kind,"deletable":false,"specification":specification}}),
            )?))
        };
        let script = Arc::new(Script {
            calls: AtomicUsize::new(0),
            requests: Mutex::new(Vec::new()),
            request_bytes: 16384,
            replies: vec![
                page(vec!["PlantDomain"], false, None, "1")?,
                page(vec!["GGIO1$ST$Ind"], false, None, "1")?,
                page(vec![], false, None, "1")?,
                reply(
                    "variableType",
                    json!({"kind":"named","name":{"kind":"vmd","item":"Status"}}),
                )?,
                reply(
                    "namedType",
                    json!({"kind":"structure","packed":false,"components":[
                        {"name":"stVal","specification":{"kind":"named","name":{"kind":"domain","domain":"PlantDomain","item":"Boolean"}}},
                        {"name":"q","specification":{"kind":"bitString","length":-13}},
                        {"name":"t","specification":{"kind":"utcTime"}}
                    ]}),
                )?,
                reply("namedType", json!({"kind":"boolean"}))?,
            ],
        });
        let captured = capture(
            &FixtureCapabilities(Arc::clone(&script)),
            CaptureJob {
                declarations:
                    ng_gateway_models::domain::ied_contract::CapturedDeclarations::Unrecorded {},
                channel_id: 1,
                revision: "1".parse()?,
                domains: vec!["PlantDomain".into()],
                principal,
            },
            65536,
            Instant::now() + Duration::from_secs(2),
            CancellationToken::new(),
        )
        .await?;
        assert_eq!(script.calls.load(Ordering::Acquire), 6);
        let model =
            super::super::observed::compile(&captured.original, &captured.metadata, 1024 * 1024)?;
        let node = model.servers()[0]
            .device("PlantDomain")
            .and_then(|device| device.node("GGIO1"))
            .and_then(|node| node.object("Ind"))
            .ok_or("resolved FCD absent")?;
        assert!(matches!(
            node.child("stVal").ok_or("resolved value absent")?.kind,
            ng_proto_iec61850::engineering::NodeKind::Value(
                ng_proto_iec61850::engineering::ValueType::Observed(
                    ng_proto_iec61850::engineering::MmsScalar::Boolean
                )
            )
        ));
        for mutation in 0..3 {
            let mut archive: serde_json::Value = serde_json::from_slice(&captured.original)?;
            let records = archive["records"]
                .as_array_mut()
                .ok_or("named archive absent")?;
            match mutation {
                0 => {
                    records.pop();
                }
                1 => {
                    records[5]["response"]["result"]["specification"] =
                        json!({"kind":"named","name":{"kind":"vmd","item":"Status"}});
                }
                _ => {
                    records[5]["operation"]["name"] =
                        json!({"kind":"association","item":"Boolean"});
                }
            }
            assert!(
                super::super::observed::compile(
                    &serde_json::to_vec(&archive)?,
                    &captured.metadata,
                    1024 * 1024
                )
                .is_err(),
                "mutation {mutation}"
            );
        }
        auth.service.stop().await?;
        Ok(())
    }

    #[tokio::test]
    async fn configuration_capture_batches_cf_without_borrowing_namespace_or_status_reads(
    ) -> Result<(), Box<dyn Error>> {
        let auth = crate::auth::tests::Fixture::new().await?;
        let principal = auth.ready().await?;
        let names = ["GGIO1$CF$Ind", "GGIO1$EX$NamPlt", "GGIO1$ST$Ind"];
        let type_reply = |components| -> Result<Bytes, Box<dyn Error>> {
            Ok(Bytes::from(serde_json::to_vec(
                &json!({"config_epoch":"1","session_epoch":"1","result":{"kind":"variableType","deletable":false,"specification":{"kind":"structure","packed":false,"components":components}}}),
            )?))
        };
        let read_reply = |value| -> Result<Bytes, Box<dyn Error>> {
            Ok(Bytes::from(serde_json::to_vec(
                &json!({"config_epoch":"1","session_epoch":"1","result":{"kind":"read","results":[{"kind":"success","value":{"kind":"structure","values":[value]}}]}}),
            )?))
        };
        let script = Arc::new(Script {
            replies: vec![
                page(vec!["PlantDomain"], false, None, "1")?,
                page(names.to_vec(), false, None, "1")?,
                page(vec![], false, None, "1")?,
                type_reply(
                    json!([{"name":"ctlModel","specification":{"kind":"integer","width":32}}]),
                )?,
                type_reply(
                    json!([{"name":"dataNs","specification":{"kind":"visibleString","length":-255}}]),
                )?,
                type_reply(json!([{"name":"stVal","specification":{"kind":"boolean"}}]))?,
                read_reply(json!({"kind":"visibleString","value":"IEC 61850-7-4:2007B"}))?,
                read_reply(json!({"kind":"integer","value":"4"}))?,
            ],
            calls: AtomicUsize::new(0),
            requests: Mutex::new(Vec::new()),
            request_bytes: 1024,
        });
        let captured = capture(
            &FixtureCapabilities(Arc::clone(&script)),
            CaptureJob {
                declarations:
                    ng_gateway_models::domain::ied_contract::CapturedDeclarations::Unrecorded {},
                channel_id: 1,
                revision: "1".parse()?,
                domains: vec!["PlantDomain".into()],
                principal,
            },
            1024 * 1024,
            Instant::now() + Duration::from_secs(3),
            CancellationToken::new(),
        )
        .await?;
        let archive: Archive<'_> = serde_json::from_slice(&captured.original)?;
        assert_eq!(script.calls.load(Ordering::Acquire), 8);
        let configuration = archive
            .records
            .iter()
            .filter(|record| matches!(record.operation, Operation::ConfigurationRead { .. }))
            .collect::<Vec<_>>();
        assert_eq!(configuration.len(), 1);
        assert!(
            matches!(&configuration[0].operation,Operation::ConfigurationRead {variables} if variables.len()==1 && variables[0].item=="GGIO1$CF$Ind")
        );
        let model = super::super::observed::compile(
            &captured.original,
            &captured.metadata,
            4 * 1024 * 1024,
        )?;
        let object = model.servers()[0]
            .device("PlantDomain")
            .ok_or("domain")?
            .node("GGIO1")
            .ok_or("LN")?
            .object("Ind")
            .ok_or("DO")?;
        assert_eq!(object.observed_reads.len(), 1);
        assert_eq!(
            object.observed_reads[0].functional_constraint,
            ng_proto_iec61850::engineering::FunctionalConstraint::Cf
        );
        assert!(
            matches!(&object.observed_reads[0].result,ng_proto_iec61850::mms::data::AccessResult::Success(ng_proto_iec61850::mms::data::Data::Structure(values)) if matches!(values.as_slice(),[ng_proto_iec61850::mms::data::Data::Integer(4)]))
        );
        auth.service.stop().await?;
        Ok(())
    }

    #[tokio::test]
    async fn namespace_capture_batches_exact_requests_and_replays_failures_and_original_values(
    ) -> Result<(), Box<dyn Error>> {
        let auth = crate::auth::tests::Fixture::new().await?;
        let principal = auth.ready().await?;
        for (object_count, request_bytes, first_batch) in [(33, 16384, 32), (5, 254, 4)] {
            let mut names = (0..object_count)
                .map(|index| format!("GGIO1$EX$Ind{index}"))
                .collect::<Vec<_>>();
            names.sort_unstable();
            let mut replies = vec![
                page(vec!["PlantDomain"], false, None, "1")?,
                page(names.iter().map(String::as_str).collect(), false, None, "1")?,
                page(vec![], false, None, "1")?,
            ];
            for _ in &names {
                replies.push(Bytes::from(serde_json::to_vec(&json!({"config_epoch":"1","session_epoch":"1","result":{
                    "kind":"variableType","deletable":false,"specification":{"kind":"structure","packed":false,"components":[
                        {"name":"dataNs","specification":{"kind":"visibleString","length":-255}}
                    ]}
                }}))?));
            }
            let mut ordered = names.clone();
            ordered.sort();
            for chunk in ordered.chunks(first_batch) {
                let results = chunk.iter().map(|name| if name.ends_with("Ind0") {
                    json!({"kind":"failure","error":3})
                } else {
                    json!({"kind":"success","value":{"kind":"structure","values":[{"kind":"visibleString","value":format!("{name}:2020A")}]}})
                }).collect::<Vec<_>>();
                replies.push(Bytes::from(serde_json::to_vec(&json!({"config_epoch":"1","session_epoch":"1","result":{"kind":"read","results":results}}))?));
            }
            let script = Arc::new(Script {
                replies,
                calls: AtomicUsize::new(0),
                requests: Mutex::new(Vec::new()),
                request_bytes,
            });
            let captured = capture(
                &FixtureCapabilities(Arc::clone(&script)),
                CaptureJob {
                declarations: ng_gateway_models::domain::ied_contract::CapturedDeclarations::Unrecorded {},
                    channel_id: 1,
                    revision: "1".parse()?,
                    domains: vec!["PlantDomain".into()],
                    principal: principal.clone(),
                },
                1024 * 1024,
                Instant::now() + Duration::from_secs(3),
                CancellationToken::new(),
            )
            .await?;
            {
                let requests = script.requests.lock().map_err(|_| "request mutex")?;
                let reads = requests
                    .iter()
                    .filter(|(id, _)| id == super::READ)
                    .collect::<Vec<_>>();
                assert_eq!(reads.len(), 2);
                assert!(reads.iter().all(|request| request.1.len() <= request_bytes));
                let first: serde_json::Value = serde_json::from_slice(&reads[0].1)?;
                let last: serde_json::Value = serde_json::from_slice(&reads[1].1)?;
                assert_eq!(
                    first["variables"]
                        .as_array()
                        .ok_or("first read variables")?
                        .len(),
                    first_batch
                );
                assert_eq!(
                    last["variables"]
                        .as_array()
                        .ok_or("last read variables")?
                        .len(),
                    1
                );
                assert_eq!(
                    last["variables"][0],
                    json!({"domain":"PlantDomain","item":ordered[first_batch]})
                );
            }
            let model = super::super::observed::compile(
                &captured.original,
                &captured.metadata,
                8 * 1024 * 1024,
            )?;
            let node = model.servers()[0]
                .device("PlantDomain")
                .ok_or("domain")?
                .node("GGIO1")
                .ok_or("LN")?;
            assert_eq!(node.objects.len(), object_count);
            assert!(matches!(
                node.object("Ind0").ok_or("failed owner")?.observed_reads[0].result,
                ng_proto_iec61850::mms::data::AccessResult::Failure(
                    ng_proto_iec61850::mms::data::AccessError::AccessDenied
                )
            ));
            assert!(node
                .objects
                .iter()
                .all(|object| object.default_values.is_empty()));
            let original: serde_json::Value = serde_json::from_slice(&captured.original)?;
            let first_read = object_count + 3;
            for mutation in 0..6 {
                let mut archive = original.clone();
                match mutation {
                    0 => {
                        archive["records"].as_array_mut().ok_or("records")?.pop();
                    }
                    1 => {
                        archive["records"][first_read]["response"]["result"]["results"]
                            .as_array_mut()
                            .ok_or("results")?
                            .pop();
                    }
                    2 => {
                        archive["records"][first_read]["operation"]["variables"][1] =
                            archive["records"][first_read]["operation"]["variables"][0].clone();
                    }
                    3 => {
                        archive["records"][first_read]["operation"]["variables"][0]["item"] =
                            json!("GGIO1$ST$Ind0");
                    }
                    4 => {
                        archive["records"][first_read]["response"]["session_epoch"] = json!("2");
                    }
                    _ => {
                        archive["records"][first_read]["response"]["result"]["results"][1]
                            ["value"] = json!({"kind":"array","values":[]});
                    }
                }
                assert!(
                    super::super::observed::compile(
                        &serde_json::to_vec(&archive)?,
                        &captured.metadata,
                        8 * 1024 * 1024
                    )
                    .is_err(),
                    "mutation {mutation}"
                );
            }
        }
        auth.service.stop().await?;
        Ok(())
    }

    /// A complete typed URCB keeps synthetic transport tests independent of field offsets.
    fn report_type() -> Result<Bytes, Box<dyn Error>> {
        let scalar = |kind| json!({"kind":kind});
        let integer = |kind, width| json!({"kind":kind,"width":width});
        let string = || json!({"kind":"visibleString","length":-129});
        let bit_string = |length| json!({"kind":"bitString","length":length});
        let components = [
            ("RptID", string()),
            ("RptEna", scalar("boolean")),
            ("Resv", scalar("boolean")),
            ("DatSet", string()),
            ("ConfRev", integer("unsigned", 32)),
            ("OptFlds", bit_string(10)),
            ("BufTm", integer("unsigned", 32)),
            ("SqNum", integer("unsigned", 8)),
            ("TrgOps", bit_string(6)),
            ("IntgPd", integer("unsigned", 32)),
            ("GI", scalar("boolean")),
        ]
        .into_iter()
        .map(|(name, specification)| json!({"name":name,"specification":specification}))
        .collect::<Vec<_>>();
        Ok(Bytes::from(serde_json::to_vec(&json!({
            "config_epoch":"1","session_epoch":"1",
            "result":{"kind":"variableType","deletable":false,"specification":{
                "kind":"structure","packed":false,"components":components
            }}
        }))?))
    }

    /// Volatile states may advance, whereas configuration changes must invalidate capture.
    fn report_read(conf_rev: &str, advanced: bool) -> Result<Bytes, Box<dyn Error>> {
        let values = json!([
            {"kind":"visibleString","value":"ActualEvents"},
            {"kind":"boolean","value":advanced},
            {"kind":"boolean","value":advanced},
            {"kind":"visibleString","value":"PlantDomain/LLN0$Events"},
            {"kind":"unsigned","value":conf_rev},
            {"kind":"bitString","hex":"0000","unused_bits":6},
            {"kind":"unsigned","value":"0"},
            {"kind":"unsigned","value":if advanced { "9" } else { "8" }},
            {"kind":"bitString","hex":"00","unused_bits":2},
            {"kind":"unsigned","value":"0"},
            {"kind":"boolean","value":advanced}
        ]);
        Ok(Bytes::from(serde_json::to_vec(&json!({
            "config_epoch":"1","session_epoch":"1",
            "result":{"kind":"read","results":[{"kind":"success","value":{"kind":"structure","values":values}}]}
        }))?))
    }

    #[tokio::test]
    async fn captured_rcb_requires_ordered_matching_configuration_witnesses_and_keeps_actual_state(
    ) -> Result<(), Box<dyn Error>> {
        let auth = crate::auth::tests::Fixture::new().await?;
        let principal = auth.ready().await?;
        for conf_rev in ["7", "8"] {
            let script = Arc::new(Script {
                replies: vec![
                    page(vec!["PlantDomain"], false, None, "1")?,
                    page(vec!["LLN0$RP$urEvents01"], false, None, "1")?,
                    page(vec!["LLN0$Events"], false, None, "1")?,
                    report_type()?,
                    report_read("7", false)?,
                    Bytes::from(serde_json::to_vec(
                        &json!({"config_epoch":"1","session_epoch":"1","result":{"kind":"dataSetMembers","deletable":false,"members":[]}}),
                    )?),
                    report_read(conf_rev, true)?,
                ],
                calls: AtomicUsize::new(0),
                requests: Mutex::new(Vec::new()),
                request_bytes: 16384,
            });
            let captured = capture(
                &FixtureCapabilities(Arc::clone(&script)),
                CaptureJob {
                declarations: ng_gateway_models::domain::ied_contract::CapturedDeclarations::Unrecorded {},
                    channel_id: 1,
                    revision: "1".parse()?,
                    domains: vec!["PlantDomain".into()],
                    principal: principal.clone(),
                },
                65536,
                Instant::now() + Duration::from_secs(2),
                CancellationToken::new(),
            )
            .await?;
            assert_eq!(script.calls.load(Ordering::Acquire), 7);
            let archive: Archive<'_> = serde_json::from_slice(&captured.original)?;
            assert!(matches!(
                archive.records[4].operation,
                Operation::ReportRead {
                    phase: ReadPhase::Before,
                    ..
                }
            ));
            assert!(matches!(
                archive.records[5].operation,
                Operation::DataSetMembers { .. }
            ));
            assert!(matches!(
                archive.records[6].operation,
                Operation::ReportRead {
                    phase: ReadPhase::After,
                    ..
                }
            ));
            let compiled = super::super::observed::compile(
                &captured.original,
                &captured.metadata,
                1024 * 1024,
            );
            if conf_rev == "8" {
                assert!(matches!(
                    compiled,
                    Err(ng_gateway_error::engineering::EngineeringError::InvalidInput(_))
                ));
                continue;
            }
            let model = compiled?;
            let report = &model.servers()[0]
                .device("PlantDomain")
                .and_then(|device| device.node("LLN0"))
                .ok_or("RCB owner absent")?
                .reports[0];
            assert_eq!(report.report_id.as_deref(), Some("ActualEvents"));
            assert_eq!(report.conf_rev, 7);
            let ng_proto_iec61850::engineering::ReportEvidence::Observed(state) = &report.evidence
            else {
                return Err("captured RCB became declared".into());
            };
            assert!(state.enabled);
            assert_eq!(state.reservation, Some(true));
            assert_eq!(state.sequence_number, 9);
            assert!(state.owner.is_none());
            for mutation in 0..5 {
                let mut archive: serde_json::Value = serde_json::from_slice(&captured.original)?;
                let records = archive["records"]
                    .as_array_mut()
                    .ok_or("archive records absent")?;
                match mutation {
                    0 => {
                        records.remove(4);
                    }
                    1 => {
                        records.remove(6);
                    }
                    2 => {
                        records.swap(5, 6);
                    }
                    3 => {
                        records.insert(5, records[4].clone());
                    }
                    _ => {
                        records[6]["response"]["session_epoch"] = json!("2");
                    }
                }
                assert!(
                    super::super::observed::compile(
                        &serde_json::to_vec(&archive)?,
                        &captured.metadata,
                        1024 * 1024
                    )
                    .is_err(),
                    "mutation {mutation}"
                );
            }
        }
        auth.service.stop().await?;
        Ok(())
    }

    #[tokio::test]
    async fn captured_dataset_replays_duplicate_slots_full_scope_and_access_in_the_common_graph(
    ) -> Result<(), Box<dyn Error>> {
        let auth = crate::auth::tests::Fixture::new().await?;
        let principal = auth.ready().await?;
        let type_reply = Bytes::from(serde_json::to_vec(
            &json!({"config_epoch":"1","session_epoch":"1","result":{"kind":"variableType","deletable":false,"specification":{"kind":"structure","packed":false,"components":[{"name":"stVal","specification":{"kind":"boolean"}}]}}}),
        )?);
        let member = json!({"name":{"kind":"domain","domain":"PlantDomain","item":"GGIO1$ST$Ind$stVal"},"alternate_access":null});
        let members_reply = |epoch: &str| -> Result<Bytes, Box<dyn Error>> {
            Ok(Bytes::from(serde_json::to_vec(
                &json!({"config_epoch":"1","session_epoch":epoch,"result":{"kind":"dataSetMembers","deletable":true,"members":[member,member,{"name":{"kind":"association","item":"nativeValue"},"alternate_access":{"entries":[{"component_name":"window","selection":{"kind":"indexRange","low_index":0,"count":2},"nested":null}]}}]}}),
            )?))
        };
        for epoch in ["1", "2"] {
            let script = Arc::new(Script {
                replies: vec![
                    page(vec!["PlantDomain"], false, None, "1")?,
                    page(vec!["GGIO1$ST$Ind"], false, None, "1")?,
                    page(vec!["LLN0$Events"], false, None, "1")?,
                    type_reply.clone(),
                    members_reply(epoch)?,
                ],
                calls: AtomicUsize::new(0),
                requests: Mutex::new(Vec::new()),
                request_bytes: 16384,
            });
            let result = capture(
                &FixtureCapabilities(Arc::clone(&script)),
                CaptureJob {
                declarations: ng_gateway_models::domain::ied_contract::CapturedDeclarations::Unrecorded {},
                    channel_id: 1,
                    revision: "1".parse()?,
                    domains: vec!["PlantDomain".into()],
                    principal: principal.clone(),
                },
                65536,
                Instant::now() + Duration::from_secs(2),
                CancellationToken::new(),
            )
            .await;
            assert_eq!(script.calls.load(Ordering::Acquire), 5);
            if epoch == "2" {
                assert!(result.is_err());
                continue;
            }
            let captured = result?;
            let model = super::super::observed::compile(
                &captured.original,
                &captured.metadata,
                1024 * 1024,
            )?;
            let device = model.servers()[0]
                .device("PlantDomain")
                .ok_or("captured domain missing")?;
            let node = device.node("LLN0").ok_or("captured list owner missing")?;
            assert!(node.declared_class.is_none());
            let set = &node.data_sets[0];
            assert_eq!(set.observed_deletable, Some(true));
            assert_eq!(set.members.len(), 3);
            assert_eq!(set.members[0].variable, set.members[1].variable);
            assert!(matches!(
                set.members[2].binding(),
                Err(ng_proto_iec61850::engineering::selection::Error::MemberAccess)
            ));
        }
        auth.service.stop().await?;
        Ok(())
    }
    #[tokio::test]
    async fn malformed_pages_cross_association_and_repeated_domain_fail_before_more_work(
    ) -> Result<(), Box<dyn Error>> {
        let auth = crate::auth::tests::Fixture::new().await?;
        let principal = auth.ready().await?;
        for (replies, maximum_calls) in [
            (vec![page(vec![], true, Some("PlantDomain"), "1")?], 1),
            (
                vec![
                    page(vec!["PlantDomain"], true, Some("PlantDomain"), "1")?,
                    page(vec!["PlantDomain"], false, None, "1")?,
                ],
                2,
            ),
            (
                vec![
                    page(vec!["PlantDomain"], false, None, "1")?,
                    page(vec!["GGIO1$ST$Ind"], false, None, "2")?,
                ],
                2,
            ),
            (
                vec![
                    page(vec!["PlantDomain"], false, None, "1")?,
                    page(vec![], false, Some("old"), "1")?,
                ],
                2,
            ),
        ] {
            let script = Arc::new(Script {
                replies,
                calls: AtomicUsize::new(0),
                requests: Mutex::new(Vec::new()),
                request_bytes: 16384,
            });
            assert!(capture(
                &FixtureCapabilities(Arc::clone(&script)),
                CaptureJob {
                declarations: ng_gateway_models::domain::ied_contract::CapturedDeclarations::Unrecorded {},
                    channel_id: 1,
                    revision: "1".parse()?,
                    domains: vec!["PlantDomain".into()],
                    principal: principal.clone()
                },
                65536,
                Instant::now() + Duration::from_secs(1),
                CancellationToken::new()
            )
            .await
            .is_err());
            assert_eq!(script.calls.load(Ordering::Acquire), maximum_calls);
        }
        let script = Arc::new(Script {
            replies: vec![],
            calls: AtomicUsize::new(0),
            requests: Mutex::new(Vec::new()),
            request_bytes: 16384,
        });
        assert!(capture(
            &FixtureCapabilities(Arc::clone(&script)),
            CaptureJob {
                declarations:
                    ng_gateway_models::domain::ied_contract::CapturedDeclarations::Unrecorded {},
                channel_id: 1,
                revision: "1".parse()?,
                domains: vec!["PlantDomain".into(), "PlantDomain".into()],
                principal
            },
            65536,
            Instant::now() + Duration::from_secs(1),
            CancellationToken::new()
        )
        .await
        .is_err());
        assert_eq!(script.calls.load(Ordering::Acquire), 0);
        auth.service.stop().await?;
        Ok(())
    }
}
