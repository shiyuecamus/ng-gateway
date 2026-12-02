//! Registered passive MMS observations; wire evidence never implies SCL semantics.

use crate::{
    config::{config_error, identifier, Limits},
    handle::MmsHandle,
};
use ng_gateway_models::artifact_platform::BinaryOsType;
use ng_gateway_sdk::{
    capability::{Context, Definition, Reply},
    error::{DriverError, DriverResult},
};
use ng_proto_iec61850::mms::{
    alternate::{AlternateAccess, Entry, Selection},
    codec as mms,
    data::{AccessResult, BinaryTime, Data, FloatingPoint},
};
use serde::{
    de::{SeqAccess, Visitor},
    ser::{Error, SerializeMap, SerializeSeq},
    Deserialize, Serialize, Serializer,
};
use std::{borrow::Cow, fmt};

pub(crate) const DIRECTORY: &str = "ng:southward:iec61850:mms:directory";
pub(crate) const TYPE: &str = "ng:southward:iec61850:mms:variable-type";
pub(crate) const NAMED_TYPE: &str = "ng:southward:iec61850:mms:named-type";
pub(crate) const MEMBERS: &str = "ng:southward:iec61850:mms:data-set-members";
pub(crate) const READ: &str = "ng:southward:iec61850:mms:passive-read";
pub(crate) const REPORT: &str = "ng:southward:iec61850:mms:report-control-read";
pub(crate) const TLS_IDENTITY: &str = "ng:southward:iec61850:tls-identity:boot";
#[derive(Serialize)]
pub(crate) struct Observation<'a, T> {
    config_epoch: String,
    session_epoch: String,
    result: &'a T,
}
fn response<T: Serialize>(
    context: &Context,
    generation: ng_gateway_sdk::ingress::IngressGeneration,
    value: &T,
) -> DriverResult<Reply> {
    context
        .respond(&Observation {
            config_epoch: generation.config_epoch.to_string(),
            session_epoch: generation.session_epoch.to_string(),
            result: value,
        })
        .map_err(Into::into)
}
const PLATFORMS: &[BinaryOsType] = &[
    BinaryOsType::Linux,
    BinaryOsType::Mac,
    BinaryOsType::Windows,
];

const fn definition(id: &'static str, request: &'static str, response: &'static str) -> Definition {
    Definition {
        id,
        permission_scope: "engineering:read",
        resource_permission: None,
        platforms: PLATFORMS,
        request_schema: request,
        response_schema: response,
        max_request_bytes: 16 * 1024,
        max_response_bytes: 2 * 1024 * 1024,
        timeout_ms: 15_000,
        requires_ready: true,
    }
}
pub(crate) const DEFINITIONS: &[Definition] = &[
    Definition {
        id: TLS_IDENTITY,
        permission_scope: "channel:read",
        resource_permission: Some(ng_gateway_sdk::capability::ResourcePermission {
            resource: "CHANNEL",
            operation: "READ",
        }),
        platforms: PLATFORMS,
        request_schema: r#"{"type":"null"}"#,
        response_schema: include_str!("query_contracts/tls-identity-response.json"),
        max_request_bytes: 4,
        max_response_bytes: 128 * 1024,
        timeout_ms: 5000,
        requires_ready: false,
    },
    definition(
        DIRECTORY,
        include_str!("query_contracts/directory-request.json"),
        include_str!("query_contracts/directory-response.json"),
    ),
    definition(
        TYPE,
        include_str!("query_contracts/type-request.json"),
        include_str!("query_contracts/type-response.json"),
    ),
    definition(
        NAMED_TYPE,
        include_str!("query_contracts/named-type-request.json"),
        include_str!("query_contracts/named-type-response.json"),
    ),
    definition(
        MEMBERS,
        include_str!("query_contracts/members-request.json"),
        include_str!("query_contracts/members-response.json"),
    ),
    definition(
        READ,
        include_str!("query_contracts/read-request.json"),
        include_str!("query_contracts/read-response.json"),
    ),
    definition(
        REPORT,
        include_str!("query_contracts/report-request.json"),
        include_str!("query_contracts/report-response.json"),
    ),
];

#[derive(Deserialize)]
#[serde(tag = "class", rename_all = "camelCase", deny_unknown_fields)]
pub(crate) enum Directory {
    Domains {
        continue_after: Option<String>,
    },
    Variables {
        domain: String,
        continue_after: Option<String>,
    },
    DataSets {
        domain: String,
        continue_after: Option<String>,
    },
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Reference {
    pub domain: String,
    pub item: String,
}
/// Named type identity has its own complete MMS scope; it is not an FC data reference.
#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase", deny_unknown_fields)]
pub(crate) enum TypeName {
    Vmd { item: String },
    Domain { domain: String, item: String },
    Association { item: String },
}
impl TypeName {
    /// Account for retained input strings without flattening their scope.
    fn retained_bytes(&self) -> usize {
        match self {
            Self::Vmd { item } | Self::Association { item } => item.capacity(),
            Self::Domain { domain, item } => domain.capacity() + item.capacity(),
        }
    }
    /// Validate the native visible identifiers before encoding a request.
    fn validate(&self) -> DriverResult<()> {
        let (item, domain) = match self {
            Self::Vmd { item } | Self::Association { item } => (item.as_str(), None),
            Self::Domain { domain, item } => (item.as_str(), Some(domain.as_str())),
        };
        for name in std::iter::once(item).chain(domain) {
            if name.is_empty()
                || name.len() > 255
                || !name.is_ascii()
                || name.bytes().any(|byte| byte.is_ascii_control())
            {
                return Err(config_error("invalid scoped MMS type name"));
            }
        }
        Ok(())
    }
    /// Borrow the exact scope for the native request owner.
    fn object(&self) -> mms::ObjectName<'_> {
        match self {
            Self::Vmd { item } => mms::ObjectName::Vmd(Cow::Borrowed(item)),
            Self::Domain { domain, item } => mms::ObjectName::Domain {
                domain: Cow::Borrowed(domain),
                item: Cow::Borrowed(item),
            },
            Self::Association { item } => mms::ObjectName::Association(Cow::Borrowed(item)),
        }
    }
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Read {
    #[serde(deserialize_with = "bounded_variables")]
    variables: Vec<Reference>,
}
fn bounded_variables<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Vec<Reference>, D::Error> {
    struct VariablesVisitor;
    impl<'de> Visitor<'de> for VariablesVisitor {
        type Value = Vec<Reference>;
        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str("one to 32 passive MMS references")
        }
        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
            let mut values = Vec::with_capacity(32);
            while let Some(value) = seq.next_element::<Reference>()? {
                if values.len() == 32 {
                    return Err(serde::de::Error::custom(
                        "MMS observation variable count exceeds 32",
                    ));
                }
                values.push(value);
            }
            Ok(values)
        }
    }
    deserializer.deserialize_seq(VariablesVisitor)
}
pub(crate) enum Query {
    Directory(Directory),
    Type(Reference),
    NamedType(TypeName),
    Members(Reference),
    Read(Read),
    Report(Reference),
}
impl Reference {
    fn validate(&self) -> DriverResult<()> {
        identifier(&self.domain)?;
        if self.item.is_empty() || self.item.len() > 255 {
            return Err(config_error("MMS query item length is invalid"));
        }
        for part in self.item.split('$') {
            identifier(part)?;
        }
        Ok(())
    }
    fn object(&self) -> mms::ObjectName<'_> {
        mms::ObjectName::Domain {
            domain: Cow::Borrowed(&self.domain),
            item: Cow::Borrowed(&self.item),
        }
    }
}
impl Query {
    pub(crate) fn retained_bytes(&self) -> DriverResult<u32> {
        let reference_bytes =
            |reference: &Reference| reference.domain.capacity() + reference.item.capacity();
        let payload = match self {
            Self::Directory(directory) => match directory {
                Directory::Domains { continue_after } => {
                    continue_after.as_ref().map_or(0, String::capacity)
                }
                Directory::Variables {
                    domain,
                    continue_after,
                }
                | Directory::DataSets {
                    domain,
                    continue_after,
                } => domain.capacity() + continue_after.as_ref().map_or(0, String::capacity),
            },
            Self::Type(reference) | Self::Members(reference) | Self::Report(reference) => {
                reference_bytes(reference)
            }
            Self::NamedType(name) => name.retained_bytes(),
            Self::Read(request) => {
                request.variables.capacity() * std::mem::size_of::<Reference>()
                    + request.variables.iter().map(reference_bytes).sum::<usize>()
            }
        };
        // Include the request's temporary encoded-access descriptor vector.
        let descriptors = match self {
            Self::Read(request) => {
                request.variables.len() * std::mem::size_of::<mms::VariableDefinition<'_>>()
            }
            Self::Report(_) => std::mem::size_of::<mms::VariableDefinition<'_>>(),
            _ => 0,
        };
        payload
            .checked_add(descriptors)
            .and_then(|bytes| bytes.checked_add(std::mem::size_of::<crate::query_owner::Job>()))
            .and_then(|bytes| u32::try_from(bytes).ok())
            .ok_or_else(|| config_error("MMS observation input accounting overflow"))
    }
    pub(crate) fn parse(id: &str, value: &[u8], limits: &Limits) -> DriverResult<Self> {
        fn parse<T: serde::de::DeserializeOwned>(value: &[u8]) -> DriverResult<T> {
            serde_json::from_slice(value)
                .map_err(|cause| config_error(format!("invalid MMS observation request: {cause}")))
        }
        let query = match id {
            DIRECTORY => Self::Directory(parse(value)?),
            TYPE => Self::Type(parse(value)?),
            NAMED_TYPE => Self::NamedType(parse(value)?),
            MEMBERS => Self::Members(parse(value)?),
            READ => Self::Read(parse(value)?),
            REPORT => Self::Report(parse(value)?),
            _ => {
                return Err(DriverError::CapabilityNotSupported {
                    capability_id: id.into(),
                })
            }
        };
        match &query {
            Self::Directory(directory) => {
                let cursor = match directory {
                    Directory::Domains { continue_after } => continue_after,
                    Directory::Variables {
                        domain,
                        continue_after,
                    }
                    | Directory::DataSets {
                        domain,
                        continue_after,
                    } => {
                        identifier(domain)?;
                        continue_after
                    }
                };
                if let Some(cursor) = cursor {
                    // MMS continuation is an opaque item identifier, including '$'.
                    if cursor.is_empty()
                        || cursor.len() > 255
                        || !cursor.is_ascii()
                        || cursor.bytes().any(|byte| byte.is_ascii_control())
                    {
                        return Err(config_error("invalid MMS directory continuation"));
                    }
                }
            }
            Self::Type(reference) | Self::Members(reference) => reference.validate()?,
            Self::NamedType(name) => name.validate()?,
            Self::Report(reference) => {
                reference.validate()?;
                let mut parts = reference.item.split('$');
                let node = parts.next();
                let kind = parts.next();
                let name = parts.next();
                if node.is_none()
                    || !matches!(kind, Some("RP" | "BR"))
                    || name.is_none()
                    || parts.next().is_some()
                {
                    return Err(config_error(
                        "RCB observation requires one complete RP/BR block; data, CO and RCB subfields are forbidden",
                    ));
                }
            }
            Self::Read(request) => {
                if request.variables.is_empty()
                    || request.variables.len() > limits.max_read_variables.min(32)
                {
                    return Err(config_error(
                        "passive MMS Read variable count exceeds its boundary",
                    ));
                }
                for variable in &request.variables {
                    variable.validate()?;
                    let mut parts = variable.item.split('$');
                    let _ = parts.next();
                    if !matches!(
                        parts.next(),
                        Some("ST" | "MX" | "SP" | "SV" | "CF" | "DC" | "EX" | "SR" | "OR" | "BL")
                    ) || parts.next().is_none()
                    {
                        return Err(config_error("passive MMS Read requires an exact data reference with an observational FC; CO and control blocks are forbidden"));
                    }
                }
            }
        }
        Ok(query)
    }
    pub(crate) fn request(&self) -> mms::Request<'_> {
        match self {
            Self::Directory(directory) => {
                let (class, scope, cursor) = match directory {
                    Directory::Domains { continue_after } => (
                        mms::ObjectClass::Domain,
                        mms::ObjectScope::Vmd,
                        continue_after,
                    ),
                    Directory::Variables {
                        domain,
                        continue_after,
                    } => (
                        mms::ObjectClass::NamedVariable,
                        mms::ObjectScope::Domain(Cow::Borrowed(domain)),
                        continue_after,
                    ),
                    Directory::DataSets {
                        domain,
                        continue_after,
                    } => (
                        mms::ObjectClass::NamedVariableList,
                        mms::ObjectScope::Domain(Cow::Borrowed(domain)),
                        continue_after,
                    ),
                };
                mms::Request::GetNameList {
                    class,
                    scope,
                    continue_after: cursor.as_deref().map(Cow::Borrowed),
                }
            }
            Self::Type(reference) => mms::Request::GetVariableAccessAttributes(reference.object()),
            Self::NamedType(name) => mms::Request::GetNamedTypeAttributes(name.object()),
            Self::Members(reference) => {
                mms::Request::GetNamedVariableListAttributes(reference.object())
            }
            Self::Read(request) => mms::Request::Read {
                specification_with_result: false,
                access: mms::VariableAccess::Explicit(
                    request
                        .variables
                        .iter()
                        .map(|variable| variable.object().into())
                        .collect(),
                ),
            },
            Self::Report(reference) => mms::Request::Read {
                specification_with_result: false,
                access: mms::VariableAccess::Explicit(vec![reference.object().into()]),
            },
        }
    }
    pub(crate) fn respond(
        &self,
        context: &Context,
        generation: ng_gateway_sdk::ingress::IngressGeneration,
        pdu: &mms::Pdu<'_>,
    ) -> DriverResult<Reply> {
        match pdu {
            mms::Pdu::Response { service, .. } => match (self, service) {
                (
                    Self::Directory(directory),
                    mms::Response::GetNameList {
                        names,
                        more_follows,
                    },
                ) => {
                    let cursor = match directory {
                        Directory::Domains { continue_after }
                        | Directory::Variables { continue_after, .. }
                        | Directory::DataSets { continue_after, .. } => continue_after.as_deref(),
                    };
                    if *more_follows
                        && (names.is_empty() || names.last().map(|name| name.as_ref()) == cursor)
                    {
                        return Err(crate::association::error(
                            "MMS directory continuation made no progress",
                        ));
                    }
                    response(
                        context,
                        generation,
                        &DirectoryResponse {
                            kind: "directory",
                            names,
                            more_follows: *more_follows,
                            continue_after: more_follows
                                .then(|| names.last().map(|name| name.as_ref()))
                                .flatten(),
                        },
                    )
                }
                (
                    Self::Type(_),
                    mms::Response::GetVariableAccessAttributes {
                        deletable,
                        specification,
                    },
                ) => response(
                    context,
                    generation,
                    &TypeResponse {
                        kind: "variableType",
                        deletable: *deletable,
                        specification: TypeView(specification),
                    },
                ),
                (
                    Self::Members(_),
                    mms::Response::GetNamedVariableListAttributes {
                        deletable,
                        variables,
                    },
                ) => response(
                    context,
                    generation,
                    &MembersResponse {
                        kind: "dataSetMembers",
                        deletable: *deletable,
                        members: Variables(variables),
                    },
                ),
                (
                    Self::NamedType(_),
                    mms::Response::GetNamedTypeAttributes {
                        deletable,
                        specification,
                    },
                ) => response(
                    context,
                    generation,
                    &TypeResponse {
                        kind: "namedType",
                        deletable: *deletable,
                        specification: TypeView(specification),
                    },
                ),
                (Self::Read(request), mms::Response::Read { results, .. })
                    if results.len() == request.variables.len() =>
                {
                    response(
                        context,
                        generation,
                        &ReadResponse {
                            kind: "read",
                            results: Results(results),
                        },
                    )
                }
                (Self::Report(_), mms::Response::Read { results, .. }) if results.len() == 1 => {
                    response(
                        context,
                        generation,
                        &ReadResponse {
                            kind: "read",
                            results: Results(results),
                        },
                    )
                }
                _ => Err(crate::association::error(
                    "MMS observation received another service or result count",
                )),
            },
            mms::Pdu::ConfirmedError { error, .. } => response(
                context,
                generation,
                &ServiceFailure {
                    kind: "serviceError",
                    class: error.class,
                    code: Decimal(error.code),
                    additional_code: error.additional_code.map(Decimal),
                    description: error.description.as_deref(),
                },
            ),
            mms::Pdu::Reject(reject) => response(
                context,
                generation,
                &RejectFailure {
                    kind: "reject",
                    reason_class: reject.reason_class,
                    reason: Decimal(reject.reason),
                },
            ),
            _ => Err(crate::association::error(
                "MMS observation received an uncorrelated PDU",
            )),
        }
    }
}

impl MmsHandle {
    pub(crate) async fn query(
        &self,
        id: &str,
        payload: bytes::Bytes,
        context: Context,
    ) -> DriverResult<Reply> {
        context.check()?;
        let live = self
            .live
            .load_full()
            .ok_or(DriverError::ServiceUnavailable)?;
        if live.cancel.is_cancelled() {
            return Err(DriverError::ServiceUnavailable);
        }
        let count = std::sync::Arc::clone(&live.query_count)
            .try_acquire_owned()
            .map_err(|_| exhausted("MMS observation operations"))?;
        let bytes = std::sync::Arc::clone(&live.query_bytes)
            .try_acquire_many_owned(32 * 1024)
            .map_err(|_| exhausted("MMS observation request bytes"))?;
        if payload.len() > 16 * 1024 {
            return Err(exhausted("MMS observation encoded input bytes"));
        }
        let query = Query::parse(id, &payload, &self.channel.config.limits)?;
        if query.retained_bytes()? > 32 * 1024 {
            return Err(exhausted("MMS observation retained input bytes"));
        }
        drop(payload);
        let (sender, receiver) = tokio::sync::oneshot::channel();
        let job = crate::query_owner::Job {
            query,
            context: context.clone(),
            generation: live.generation,
            reply: Some(sender),
            count,
            bytes,
        };
        context.observe(async {
            tokio::select! { biased;
                _ = live.cancel.cancelled() => Err(DriverError::ServiceUnavailable),
                result = live.query_tx.send(job) => result.map_err(|_| DriverError::ServiceUnavailable),
            }
        }).await?;
        let reply = context
            .observe(async {
                tokio::select! { biased;
                    _ = live.cancel.cancelled() => Err(DriverError::ServiceUnavailable),
                    result = receiver => result.map_err(|_| DriverError::ServiceUnavailable)?,
                }
            })
            .await?;
        context.check()?;
        let current = self.live.load();
        if !current
            .as_ref()
            .is_some_and(|current| std::sync::Arc::ptr_eq(current, &live))
        {
            return Err(DriverError::ServiceUnavailable);
        }
        Ok(reply)
    }
}
fn exhausted(resource: &str) -> DriverError {
    DriverError::ResourceExhausted {
        resource: resource.into(),
    }
}

#[derive(Serialize)]
struct DirectoryResponse<'a, 'wire> {
    kind: &'static str,
    names: &'a [Cow<'wire, str>],
    more_follows: bool,
    continue_after: Option<&'a str>,
}
#[derive(Serialize)]
struct TypeResponse<'a, 'wire> {
    kind: &'static str,
    deletable: bool,
    specification: TypeView<'a, 'wire>,
}
#[derive(Serialize)]
struct MembersResponse<'a, 'wire> {
    kind: &'static str,
    deletable: bool,
    members: Variables<'a, 'wire>,
}
#[derive(Serialize)]
struct ReadResponse<'a, 'wire> {
    kind: &'static str,
    results: Results<'a, 'wire>,
}
#[derive(Serialize)]
struct ServiceFailure<'a> {
    kind: &'static str,
    class: u32,
    code: Decimal,
    additional_code: Option<Decimal>,
    description: Option<&'a str>,
}
#[derive(Serialize)]
struct RejectFailure {
    kind: &'static str,
    reason_class: u32,
    reason: Decimal,
}
struct Decimal(i128);
impl Serialize for Decimal {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(&self.0)
    }
}
struct Unsigned(u128);
impl Serialize for Unsigned {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(&self.0)
    }
}
struct Hex<'a>(&'a [u8]);
impl fmt::Display for Hex<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        for byte in self.0 {
            write!(formatter, "{byte:02x}")?;
        }
        Ok(())
    }
}
impl Serialize for Hex<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
enum NameView<'a> {
    Vmd { item: &'a str },
    Domain { domain: &'a str, item: &'a str },
    Association { item: &'a str },
}
impl<'a, 'wire> From<&'a mms::ObjectName<'wire>> for NameView<'a> {
    fn from(name: &'a mms::ObjectName<'wire>) -> Self {
        match name {
            mms::ObjectName::Vmd(item) => Self::Vmd { item },
            mms::ObjectName::Domain { domain, item } => Self::Domain { domain, item },
            mms::ObjectName::Association(item) => Self::Association { item },
        }
    }
}
struct TypeView<'a, 'wire>(&'a mms::TypeSpecification<'wire>);
impl Serialize for TypeView<'_, '_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(None)?;
        macro_rules! kind {
            ($name:literal) => {
                map.serialize_entry("kind", $name)?;
            };
        }
        match self.0 {
            mms::TypeSpecification::Named(name) => {
                kind!("named");
                map.serialize_entry("name", &NameView::from(name))?;
            }
            mms::TypeSpecification::Array {
                packed,
                elements,
                element,
            } => {
                kind!("array");
                map.serialize_entry("packed", packed)?;
                map.serialize_entry("elements", elements)?;
                map.serialize_entry("element", &TypeView(element))?;
            }
            mms::TypeSpecification::Structure { packed, components } => {
                kind!("structure");
                map.serialize_entry("packed", packed)?;
                map.serialize_entry("components", &Components(components))?;
            }
            mms::TypeSpecification::Boolean => {
                kind!("boolean");
            }
            mms::TypeSpecification::BitString(length) => {
                kind!("bitString");
                map.serialize_entry("length", length)?;
            }
            mms::TypeSpecification::Integer(width) => {
                kind!("integer");
                map.serialize_entry("width", width)?;
            }
            mms::TypeSpecification::Unsigned(width) => {
                kind!("unsigned");
                map.serialize_entry("width", width)?;
            }
            mms::TypeSpecification::FloatingPoint {
                format_width,
                exponent_width,
            } => {
                kind!("floatingPoint");
                map.serialize_entry("format_width", format_width)?;
                map.serialize_entry("exponent_width", exponent_width)?;
            }
            mms::TypeSpecification::OctetString(length) => {
                kind!("octetString");
                map.serialize_entry("length", length)?;
            }
            mms::TypeSpecification::VisibleString(length) => {
                kind!("visibleString");
                map.serialize_entry("length", length)?;
            }
            mms::TypeSpecification::GeneralizedTime => {
                kind!("generalizedTime");
            }
            mms::TypeSpecification::BinaryTime(date) => {
                kind!("binaryTime");
                map.serialize_entry("date", date)?;
            }
            mms::TypeSpecification::Bcd(width) => {
                kind!("bcd");
                map.serialize_entry("width", width)?;
            }
            mms::TypeSpecification::ObjectIdentifier => {
                kind!("objectIdentifier");
            }
            mms::TypeSpecification::MmsString(length) => {
                kind!("mmsString");
                map.serialize_entry("length", length)?;
            }
            mms::TypeSpecification::UtcTime => {
                kind!("utcTime");
            }
        }
        map.end()
    }
}
struct Components<'a, 'wire>(&'a [mms::TypeComponent<'wire>]);
impl Serialize for Components<'_, '_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        #[derive(Serialize)]
        struct Component<'a, 'wire> {
            name: Option<&'a str>,
            specification: TypeView<'a, 'wire>,
        }
        let mut seq = serializer.serialize_seq(Some(self.0.len()))?;
        for component in self.0 {
            seq.serialize_element(&Component {
                name: component.name.as_deref(),
                specification: TypeView(&component.specification),
            })?;
        }
        seq.end()
    }
}
struct Variables<'a, 'wire>(&'a [mms::VariableDefinition<'wire>]);
impl Serialize for Variables<'_, '_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        #[derive(Serialize)]
        struct Variable<'a, 'wire> {
            name: NameView<'a>,
            alternate_access: Option<AlternateView<'a, 'wire>>,
        }
        let mut seq = serializer.serialize_seq(Some(self.0.len()))?;
        for variable in self.0 {
            seq.serialize_element(&Variable {
                name: NameView::from(&variable.name),
                alternate_access: variable.alternate_access.as_ref().map(AlternateView),
            })?;
        }
        seq.end()
    }
}
struct AlternateView<'a, 'wire>(&'a AlternateAccess<'wire>);
impl Serialize for AlternateView<'_, '_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        #[derive(Serialize)]
        struct Alternate<'a, 'wire> {
            entries: Entries<'a, 'wire>,
        }
        Alternate {
            entries: Entries(&self.0.entries),
        }
        .serialize(serializer)
    }
}
struct Entries<'a, 'wire>(&'a [Entry<'wire>]);
impl Serialize for Entries<'_, '_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        #[derive(Serialize)]
        struct EntryView<'a, 'wire> {
            component_name: Option<&'a str>,
            selection: SelectionView<'a>,
            nested: Option<AlternateView<'a, 'wire>>,
        }
        let mut seq = serializer.serialize_seq(Some(self.0.len()))?;
        for entry in self.0 {
            seq.serialize_element(&EntryView {
                component_name: entry.component_name.as_deref(),
                selection: (&entry.selection).into(),
                nested: entry.nested.as_ref().map(AlternateView),
            })?;
        }
        seq.end()
    }
}
#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
enum SelectionView<'a> {
    Component { name: &'a str },
    Index { index: u32 },
    IndexRange { low_index: u32, count: u32 },
    AllElements,
}
impl<'a, 'wire> From<&'a Selection<'wire>> for SelectionView<'a> {
    fn from(selection: &'a Selection<'wire>) -> Self {
        match selection {
            Selection::Component(name) => Self::Component { name },
            Selection::Index(index) => Self::Index { index: *index },
            Selection::IndexRange { low_index, count } => Self::IndexRange {
                low_index: *low_index,
                count: *count,
            },
            Selection::AllElements => Self::AllElements,
        }
    }
}
struct Results<'a, 'wire>(&'a [AccessResult<'wire>]);
impl Serialize for Results<'_, '_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        #[derive(Serialize)]
        #[serde(tag = "kind", rename_all = "camelCase")]
        enum ResultView<'a, 'wire> {
            Success { value: DataView<'a, 'wire> },
            Failure { code: Decimal },
        }
        let mut seq = serializer.serialize_seq(Some(self.0.len()))?;
        for result in self.0 {
            seq.serialize_element(&match result {
                AccessResult::Success(data) => ResultView::Success {
                    value: DataView(data),
                },
                AccessResult::Failure(cause) => ResultView::Failure {
                    code: Decimal((*cause).into()),
                },
            })?;
        }
        seq.end()
    }
}
struct Values<'a, 'wire>(&'a [Data<'wire>]);
impl Serialize for Values<'_, '_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut seq = serializer.serialize_seq(Some(self.0.len()))?;
        for data in self.0 {
            seq.serialize_element(&DataView(data))?;
        }
        seq.end()
    }
}
struct DataView<'a, 'wire>(&'a Data<'wire>);
impl Serialize for DataView<'_, '_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(None)?;
        macro_rules! kind {
            ($name:literal) => {
                map.serialize_entry("kind", $name)?;
            };
        }
        match self.0 {
            Data::Array(values) => {
                kind!("array");
                map.serialize_entry("values", &Values(values))?;
            }
            Data::Structure(values) => {
                kind!("structure");
                map.serialize_entry("values", &Values(values))?;
            }
            Data::Boolean(value) => {
                kind!("boolean");
                map.serialize_entry("value", value)?;
            }
            Data::BitString(value) | Data::BooleanArray(value) => {
                map.serialize_entry(
                    "kind",
                    if matches!(self.0, Data::BitString(_)) {
                        "bitString"
                    } else {
                        "booleanArray"
                    },
                )?;
                let bits = value.as_bits().map_err(S::Error::custom)?;
                map.serialize_entry("unused_bits", &bits.unused_bits())?;
                map.serialize_entry("hex", &Hex(bits.bytes()))?;
            }
            Data::Integer(value) => {
                kind!("integer");
                map.serialize_entry("value", &Decimal(*value))?;
            }
            Data::Unsigned(value) => {
                kind!("unsigned");
                map.serialize_entry("value", &Unsigned(*value))?;
            }
            Data::Float(FloatingPoint::Binary32(bits)) => {
                kind!("binary32");
                map.serialize_entry("hex", &Hex(&bits.to_be_bytes()))?;
            }
            Data::Float(FloatingPoint::Binary64(bits)) => {
                kind!("binary64");
                map.serialize_entry("hex", &Hex(&bits.to_be_bytes()))?;
            }
            Data::OctetString(bytes) => {
                kind!("octetString");
                map.serialize_entry("hex", &Hex(bytes))?;
            }
            Data::VisibleString(value) => {
                kind!("visibleString");
                map.serialize_entry("value", value)?;
            }
            Data::MmsString(value) => {
                kind!("mmsString");
                map.serialize_entry("value", value)?;
            }
            Data::BinaryTime(time) => {
                kind!("binaryTime");
                let bytes: &[u8] = match time {
                    BinaryTime::TimeOnly(bytes) => bytes,
                    BinaryTime::TimeAndDate(bytes) => bytes,
                };
                map.serialize_entry("hex", &Hex(bytes))?;
            }
            Data::ObjectIdentifier(oid) => {
                kind!("objectIdentifier");
                map.serialize_entry("hex", &Hex(oid.contents()))?;
            }
            Data::UtcTime(bytes) => {
                kind!("utcTime");
                map.serialize_entry("hex", &Hex(bytes))?;
            }
        }
        map.end()
    }
}
