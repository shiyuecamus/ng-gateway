//! Reconstruct exact captured MMS facts into the canonical protocol model.

use super::mms_capture::{DirectoryClass, Envelope, Operation, ReadPhase, Record, TypeName};
use ng_proto_iec61850::{
    asn1::{BitStringValue, DecodeBudget, Limits as SchemaLimits, ObjectIdentifier},
    engineering::{
        directory::{Name as DirectoryName, Page as DirectoryPage, Stream as DirectoryStream},
        observation,
        work::Work,
        FunctionalConstraint, Model,
    },
    error::ProtocolError,
    mms::{
        alternate::{AlternateAccess, Entry, Selection},
        codec::{ObjectName, TypeComponent, TypeSpecification, VariableDefinition},
        data::{AccessResult, BinaryTime, Data, FloatingPoint},
        named::{Definition as NamedDefinition, Resolver as TypeResolver},
        report::rcb::{Kind, Layout},
    },
};
use serde::Deserialize;
use serde_json::value::RawValue;
use std::{
    borrow::Cow,
    collections::{btree_map::Entry as MapEntry, BTreeMap, BTreeSet},
    fmt,
    mem::size_of,
};

/// A bounded replay failure retains its original integrity and capacity category.
#[derive(Debug)]
pub enum Error {
    Capacity(&'static str),
    Integrity(&'static str),
    InvalidInput(String),
    Stopping,
    Deadline,
}

impl fmt::Display for Error {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Capacity(reason) | Self::Integrity(reason) => formatter.write_str(reason),
            Self::InvalidInput(reason) => formatter.write_str(reason),
            Self::Stopping => formatter.write_str("observed replay stopped"),
            Self::Deadline => formatter.write_str("observed replay deadline elapsed"),
        }
    }
}

impl std::error::Error for Error {}

/// Retain the unconsumed portion of the actual admitted archive and record scratch.
pub fn archive_scratch(maximum: usize, original_bytes: usize) -> Result<usize, Error> {
    let header = original_bytes
        .checked_mul(3)
        .ok_or(Error::Capacity("observed replay scratch"))?;
    maximum
        .checked_sub(header)
        .ok_or(Error::Capacity("observed type descriptors"))
}

/// Archive order preserves the configuration interval witnessed by the capture worker.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ReplayPhase {
    Directory,
    Before,
    Model,
    Namespace,
    After,
}

/// Original page values remain retained while one exact stream checks pagination.
struct DirectoryRecord<'archive> {
    class: DirectoryClass,
    domain: Option<&'archive str>,
    requested_after: Option<&'archive str>,
    names: Vec<Cow<'archive, str>>,
    more_follows: bool,
    continue_after: Option<Cow<'archive, str>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TypeResult<'a> {
    kind: String,
    #[serde(rename = "deletable")]
    _deletable: bool,
    #[serde(borrow)]
    specification: &'a RawValue,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Component<'a> {
    #[serde(borrow)]
    name: Option<Cow<'a, str>>,
    #[serde(borrow)]
    specification: &'a RawValue,
}
#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase", deny_unknown_fields)]
enum Name<'a> {
    Vmd {
        #[serde(borrow)]
        item: Cow<'a, str>,
    },
    Domain {
        #[serde(borrow)]
        domain: Cow<'a, str>,
        #[serde(borrow)]
        item: Cow<'a, str>,
    },
    Association {
        #[serde(borrow)]
        item: Cow<'a, str>,
    },
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MemberResult<'a> {
    kind: Cow<'a, str>,
    deletable: bool,
    #[serde(borrow)]
    members: Vec<Member<'a>>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Member<'a> {
    #[serde(borrow)]
    name: Name<'a>,
    #[serde(borrow)]
    alternate_access: Option<Access<'a>>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Access<'a> {
    #[serde(borrow)]
    entries: Vec<AccessEntry<'a>>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AccessEntry<'a> {
    #[serde(borrow)]
    component_name: Option<Cow<'a, str>>,
    #[serde(borrow)]
    selection: AccessSelection<'a>,
    #[serde(borrow)]
    nested: Option<Access<'a>>,
}
#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase", deny_unknown_fields)]
enum AccessSelection<'a> {
    Component {
        #[serde(borrow)]
        name: Cow<'a, str>,
    },
    Index {
        index: u32,
    },
    IndexRange {
        low_index: u32,
        count: u32,
    },
    AllElements,
}

impl<'a> From<Name<'a>> for ObjectName<'a> {
    fn from(value: Name<'a>) -> Self {
        match value {
            Name::Vmd { item } => Self::Vmd(item),
            Name::Domain { domain, item } => Self::Domain { domain, item },
            Name::Association { item } => Self::Association(item),
        }
    }
}
struct RawList<'a, const MAX: usize>(Vec<&'a RawValue>);
impl<'de, const MAX: usize> Deserialize<'de> for RawList<'de, MAX> {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Values<const MAX: usize>;
        impl<'de, const MAX: usize> serde::de::Visitor<'de> for Values<MAX> {
            type Value = RawList<'de, MAX>;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("bounded complete RCB values")
            }
            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> Result<Self::Value, A::Error> {
                let mut values = Vec::new();
                while let Some(value) = seq.next_element::<&'de RawValue>()? {
                    if values.len() == MAX {
                        return Err(serde::de::Error::custom(
                            "MMS values exceed their field bound",
                        ));
                    }
                    values.try_reserve(1).map_err(serde::de::Error::custom)?;
                    values.push(value);
                }
                Ok(RawList(values))
            }
        }
        deserializer.deserialize_seq(Values::<MAX>)
    }
}

struct Fields<'a>(BTreeMap<String, &'a RawValue>);
impl<'de> Deserialize<'de> for Fields<'de> {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct FieldsVisitor;
        impl<'de> serde::de::Visitor<'de> for FieldsVisitor {
            type Value = Fields<'de>;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("unique bounded MMS type fields")
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut map: A,
            ) -> Result<Self::Value, A::Error> {
                let mut fields = BTreeMap::new();
                while let Some(key) = map.next_key::<String>()? {
                    if fields.len() == 5 || fields.contains_key(&key) {
                        return Err(serde::de::Error::custom(
                            "repeated or excessive MMS type field",
                        ));
                    }
                    fields.insert(key, map.next_value::<&'de RawValue>()?);
                }
                Ok(Fields(fields))
            }
        }
        deserializer.deserialize_map(FieldsVisitor)
    }
}
impl<'a> Fields<'a> {
    fn parse(raw: &'a RawValue) -> Result<Self, Error> {
        serde_json::from_str(raw.get())
            .map_err(|_| Error::Integrity("invalid or repeated observed type fields"))
    }
    fn only(&self, names: &[&str]) -> Result<(), Error> {
        if self.0.len() != names.len() || !self.0.keys().all(|name| names.contains(&name.as_str()))
        {
            return Err(Error::Integrity(
                "observed type fields do not match its kind",
            ));
        }
        Ok(())
    }
    fn read<T: Deserialize<'a>>(&self, name: &str) -> Result<T, Error> {
        let raw = self.raw(name)?;
        serde_json::from_str(raw.get())
            .map_err(|_| Error::Integrity("invalid observed type field value"))
    }
    fn raw(&self, name: &str) -> Result<&'a RawValue, Error> {
        self.0
            .get(name)
            .copied()
            .ok_or(Error::Integrity("observed type field is missing"))
    }
}
struct Budget {
    remaining: usize,
    nodes: usize,
}
impl Budget {
    /// Reconstruct exact passive-read values; no declaration or calendar defaults are supplied.
    fn read_value<'a>(&mut self, raw: &'a RawValue, depth: usize) -> Result<Data<'a>, Error> {
        if depth > 64 || self.nodes >= 65536 {
            return Err(Error::Capacity("captured value depth or nodes"));
        }
        self.nodes += 1;
        self.charge(size_of::<Data<'_>>() * 2)?;
        let fields = Fields::parse(raw)?;
        let kind: Cow<'a, str> = fields.read("kind")?;
        match kind.as_ref() {
            "array" | "structure" => {
                fields.only(&["kind", "values"])?;
                let values: RawList<'a, 4096> = fields.read("values")?;
                self.charge(
                    values
                        .0
                        .len()
                        .checked_mul(size_of::<Data<'_>>() * 2)
                        .ok_or(Error::Capacity("captured aggregate values"))?,
                )?;
                let mut data = Vec::new();
                data.try_reserve_exact(values.0.len())
                    .map_err(|_| Error::Capacity("captured value allocation"))?;
                for value in values.0 {
                    data.push(self.read_value(value, depth + 1)?);
                }
                Ok(if kind == "array" {
                    Data::Array(data)
                } else {
                    Data::Structure(data)
                })
            }
            "boolean" | "visibleString" | "mmsString" | "integer" | "unsigned" => {
                fields.only(&["kind", "value"])?;
                Ok(match kind.as_ref() {
                    "boolean" => Data::Boolean(fields.read("value")?),
                    "visibleString" => Data::VisibleString(fields.read("value")?),
                    "mmsString" => Data::MmsString(fields.read("value")?),
                    "integer" => {
                        let value: Cow<'a, str> = fields.read("value")?;
                        Data::Integer(
                            value
                                .parse()
                                .map_err(|_| Error::Integrity("captured integer"))?,
                        )
                    }
                    "unsigned" => {
                        let value: Cow<'a, str> = fields.read("value")?;
                        Data::Unsigned(
                            value
                                .parse()
                                .map_err(|_| Error::Integrity("captured unsigned"))?,
                        )
                    }
                    _ => return Err(Error::Integrity("captured scalar kind")),
                })
            }
            "bitString" | "booleanArray" => {
                fields.only(&["kind", "hex", "unused_bits"])?;
                let hex: Cow<'a, str> = fields.read("hex")?;
                let bits =
                    BitStringValue::new(Cow::Owned(self.hex(&hex)?), fields.read("unused_bits")?)
                        .map_err(|_| Error::Integrity("captured bit string"))?;
                Ok(if kind == "bitString" {
                    Data::BitString(bits)
                } else {
                    Data::BooleanArray(bits)
                })
            }
            "binary32" | "binary64" | "octetString" | "binaryTime" | "utcTime"
            | "objectIdentifier" => {
                fields.only(&["kind", "hex"])?;
                let hex: Cow<'a, str> = fields.read("hex")?;
                let bytes = self.hex(&hex)?;
                Ok(match kind.as_ref() {
                    "binary32" => Data::Float(FloatingPoint::Binary32(u32::from_be_bytes(
                        bytes
                            .as_slice()
                            .try_into()
                            .map_err(|_| Error::Integrity("captured binary32"))?,
                    ))),
                    "binary64" => Data::Float(FloatingPoint::Binary64(u64::from_be_bytes(
                        bytes
                            .as_slice()
                            .try_into()
                            .map_err(|_| Error::Integrity("captured binary64"))?,
                    ))),
                    "octetString" => Data::OctetString(Cow::Owned(bytes)),
                    "binaryTime" => Data::BinaryTime(match bytes.len() {
                        4 => BinaryTime::TimeOnly(
                            bytes
                                .as_slice()
                                .try_into()
                                .map_err(|_| Error::Integrity("captured binary time"))?,
                        ),
                        6 => BinaryTime::TimeAndDate(
                            bytes
                                .as_slice()
                                .try_into()
                                .map_err(|_| Error::Integrity("captured binary time"))?,
                        ),
                        _ => return Err(Error::Integrity("captured binary time length")),
                    }),
                    "utcTime" => Data::UtcTime(
                        bytes
                            .as_slice()
                            .try_into()
                            .map_err(|_| Error::Integrity("captured UTC time"))?,
                    ),
                    "objectIdentifier" => {
                        let mut retention = ng_proto_iec61850::asn1::retention::Budget::new(
                            ng_proto_iec61850::asn1::retention::Limits {
                                max_depth: 64,
                                max_nodes: 65536,
                                max_bytes: self.remaining,
                            },
                        )
                        .map_err(|_| Error::Capacity("captured OID bytes"))?;
                        let oid = ObjectIdentifier::new(&bytes)
                            .and_then(|oid| oid.retain(&mut retention))
                            .map_err(|_| Error::Integrity("captured OID"))?;
                        self.charge(retention.used_bytes())?;
                        Data::ObjectIdentifier(oid)
                    }
                    _ => return Err(Error::Integrity("captured octet kind")),
                })
            }
            _ => Err(Error::Integrity("unsupported captured data choice")),
        }
    }

    fn hex(&mut self, value: &str) -> Result<Vec<u8>, Error> {
        if !value.len().is_multiple_of(2) || value.len() > 2 * 1024 * 1024 {
            return Err(Error::Integrity("invalid MMS octet encoding"));
        }
        self.charge(value.len())?;
        let mut bytes = Vec::new();
        bytes
            .try_reserve_exact(value.len() / 2)
            .map_err(|_| Error::Capacity("MMS octet allocation"))?;
        for pair in value.as_bytes().as_chunks::<2>().0.iter() {
            let pair = std::str::from_utf8(pair)
                .map_err(|_| Error::Integrity("invalid MMS hex octets"))?;
            bytes.push(
                u8::from_str_radix(pair, 16)
                    .map_err(|_| Error::Integrity("invalid MMS hex octets"))?,
            );
        }
        Ok(bytes)
    }

    fn access<'a>(
        &mut self,
        value: Access<'a>,
        depth: usize,
    ) -> Result<AlternateAccess<'a>, Error> {
        if depth > 64 || value.entries.is_empty() || value.entries.len() > 65536 {
            return Err(Error::Capacity(
                "captured native access depth or cardinality",
            ));
        }
        self.nodes = self
            .nodes
            .checked_add(value.entries.len())
            .filter(|nodes| *nodes <= 65536)
            .ok_or(Error::Capacity("captured native access nodes"))?;
        self.charge(
            value
                .entries
                .len()
                .checked_mul(size_of::<Entry<'_>>() * 2)
                .ok_or(Error::Capacity("captured access descriptors"))?,
        )?;
        let mut entries = Vec::new();
        entries
            .try_reserve_exact(value.entries.len())
            .map_err(|_| Error::Capacity("captured access allocation"))?;
        for entry in value.entries {
            let selection = match entry.selection {
                AccessSelection::Component { name } => Selection::Component(name),
                AccessSelection::Index { index } => Selection::Index(index),
                AccessSelection::IndexRange { low_index, count } => {
                    Selection::IndexRange { low_index, count }
                }
                AccessSelection::AllElements => Selection::AllElements,
            };
            let nested = entry
                .nested
                .map(|access| self.access(access, depth + 1))
                .transpose()?;
            entries.push(Entry {
                component_name: entry.component_name,
                selection,
                nested,
            });
        }
        Ok(AlternateAccess { entries })
    }
    fn charge(&mut self, bytes: usize) -> Result<(), Error> {
        self.remaining = self
            .remaining
            .checked_sub(bytes)
            .ok_or(Error::Capacity("observed type descriptors"))?;
        Ok(())
    }
    fn specification<'a>(
        &mut self,
        raw: &'a RawValue,
        depth: usize,
    ) -> Result<TypeSpecification<'a>, Error> {
        if depth > 64 || self.nodes >= 65536 {
            return Err(Error::Capacity("observed type depth or nodes"));
        }
        self.nodes += 1;
        self.charge(size_of::<TypeSpecification<'_>>() * 2)?;
        let fields = Fields::parse(raw)?;
        let kind: Cow<'a, str> = fields.read("kind")?;
        let result = match kind.as_ref() {
            "named" => {
                fields.only(&["kind", "name"])?;
                let name: Name<'a> = fields.read("name")?;
                TypeSpecification::Named(match name {
                    Name::Vmd { item } => ObjectName::Vmd(item),
                    Name::Domain { domain, item } => ObjectName::Domain { domain, item },
                    Name::Association { item } => ObjectName::Association(item),
                })
            }
            "array" => {
                fields.only(&["kind", "packed", "elements", "element"])?;
                TypeSpecification::Array {
                    packed: fields.read("packed")?,
                    elements: fields.read("elements")?,
                    element: Box::new(self.specification(fields.raw("element")?, depth + 1)?),
                }
            }
            "structure" => {
                fields.only(&["kind", "packed", "components"])?;
                let components: Vec<Component<'a>> = fields.read("components")?;
                if components.len() > 65536 - self.nodes {
                    return Err(Error::Capacity("observed type component count"));
                }
                self.charge(
                    components
                        .len()
                        .checked_mul(size_of::<TypeComponent<'_>>() * 2)
                        .ok_or(Error::Capacity("observed component descriptors"))?,
                )?;
                let mut parsed = Vec::new();
                parsed
                    .try_reserve_exact(components.len())
                    .map_err(|_| Error::Capacity("observed component allocation"))?;
                for component in components {
                    parsed.push(TypeComponent {
                        name: component.name,
                        specification: self.specification(component.specification, depth + 1)?,
                    });
                }
                TypeSpecification::Structure {
                    packed: fields.read("packed")?,
                    components: parsed,
                }
            }
            "bitString" | "octetString" | "visibleString" | "mmsString" => {
                fields.only(&["kind", "length"])?;
                let length = fields.read("length")?;
                match kind.as_ref() {
                    "bitString" => TypeSpecification::BitString(length),
                    "octetString" => TypeSpecification::OctetString(length),
                    "visibleString" => TypeSpecification::VisibleString(length),
                    _ => TypeSpecification::MmsString(length),
                }
            }
            "integer" | "unsigned" | "bcd" => {
                fields.only(&["kind", "width"])?;
                let width = fields.read("width")?;
                match kind.as_ref() {
                    "integer" => TypeSpecification::Integer(width),
                    "unsigned" => TypeSpecification::Unsigned(width),
                    _ => TypeSpecification::Bcd(width),
                }
            }
            "floatingPoint" => {
                fields.only(&["kind", "format_width", "exponent_width"])?;
                TypeSpecification::FloatingPoint {
                    format_width: fields.read("format_width")?,
                    exponent_width: fields.read("exponent_width")?,
                }
            }
            "binaryTime" => {
                fields.only(&["kind", "date"])?;
                TypeSpecification::BinaryTime(fields.read("date")?)
            }
            "boolean" | "generalizedTime" | "objectIdentifier" | "utcTime" => {
                fields.only(&["kind"])?;
                match kind.as_ref() {
                    "boolean" => TypeSpecification::Boolean,
                    "generalizedTime" => TypeSpecification::GeneralizedTime,
                    "objectIdentifier" => TypeSpecification::ObjectIdentifier,
                    _ => TypeSpecification::UtcTime,
                }
            }
            _ => return Err(Error::Integrity("unknown observed type kind")),
        };
        Ok(result)
    }
}

/// Extract original scoped dependencies with bounded scratch before another native query.
pub fn named_references(response: &[u8], maximum: usize) -> Result<Vec<TypeName>, Error> {
    let envelope: Envelope<'_> = serde_json::from_slice(response)
        .map_err(|_| Error::Integrity("invalid type dependency envelope"))?;
    let fields = Fields::parse(envelope.result)?;
    fields.only(&["kind", "deletable", "specification"])?;
    if !matches!(
        fields.read::<Cow<'_, str>>("kind")?.as_ref(),
        "variableType" | "namedType"
    ) {
        return Err(Error::Integrity("type dependency response kind"));
    }
    let mut budget = Budget {
        remaining: maximum,
        nodes: 0,
    };
    budget.charge(
        response
            .len()
            .checked_mul(3)
            .ok_or(Error::Capacity("type dependency scratch"))?,
    )?;
    let specification = budget.specification(fields.raw("specification")?, 1)?;
    let mut types = DecodeBudget::new(SchemaLimits {
        max_items: 65536,
        max_allocation_bytes: budget.remaining,
        max_work: maximum.saturating_mul(4),
        ..SchemaLimits::default()
    })
    .map_err(protocol_error)?;
    let references = specification
        .named_references(64, &mut types)
        .map_err(protocol_error)?;
    budget.charge(types.usage().allocation_bytes)?;
    budget.charge(
        references
            .len()
            .checked_mul(size_of::<TypeName>())
            .ok_or(Error::Capacity("named dependency descriptors"))?,
    )?;
    let mut result = Vec::new();
    result
        .try_reserve_exact(references.len())
        .map_err(|_| Error::Capacity("named dependency allocation"))?;
    let copy = |value: &str, budget: &mut Budget| -> Result<String, Error> {
        if value.is_empty()
            || value.len() > 255
            || !value.is_ascii()
            || value.bytes().any(|byte| byte.is_ascii_control())
        {
            return Err(Error::Integrity("invalid scoped type dependency"));
        }
        budget.charge(value.len())?;
        let mut text = String::new();
        text.try_reserve_exact(value.len())
            .map_err(|_| Error::Capacity("type dependency identifier"))?;
        text.push_str(value);
        Ok(text)
    };
    for name in references {
        result.push(match name {
            ObjectName::Vmd(item) => TypeName::Vmd {
                item: copy(item, &mut budget)?,
            },
            ObjectName::Domain { domain, item } => TypeName::Domain {
                domain: copy(domain, &mut budget)?,
                item: copy(item, &mut budget)?,
            },
            ObjectName::Association(item) => TypeName::Association {
                item: copy(item, &mut budget)?,
            },
        });
    }
    Ok(result)
}

/// Reconstruct a complete graph from one verified capture association and its exact records.
pub fn replay(
    records: &[Record<'_>],
    configuration_epoch: &str,
    association_epoch: &str,
    maximum: usize,
    remaining: usize,
    checkpoint: &mut dyn FnMut() -> Result<(), ProtocolError>,
) -> Result<Model, Error> {
    let mut budget = Budget {
        remaining,
        nodes: 0,
    };
    let mut domains = BTreeSet::new();
    let mut specifications = Vec::new();
    let mut captured_reads = BTreeMap::new();
    let mut data_sets = Vec::new();
    let mut report_types = BTreeMap::new();
    let mut named_types = BTreeMap::new();
    let mut report_before = BTreeMap::new();
    let mut completed_reports = BTreeSet::new();
    let mut reports = Vec::new();
    let mut phase = ReplayPhase::Directory;
    let mut directory_records = Vec::new();
    for record in records {
        checkpoint().map_err(protocol_error)?;
        let envelope: Envelope<'_> = serde_json::from_str(record.response.get())
            .map_err(|_| Error::Integrity("invalid captured envelope"))?;
        if envelope.config_epoch != configuration_epoch
            || envelope.session_epoch != association_epoch
        {
            return Err(Error::Integrity("observed source mixes associations"));
        }
        match &record.operation {
            Operation::NamedType { name } => {
                if matches!(phase, ReplayPhase::Namespace | ReplayPhase::After) {
                    return Err(Error::Integrity(
                        "named definition lies outside RCB witnesses",
                    ));
                }
                let fields = Fields::parse(envelope.result)?;
                fields.only(&["kind", "deletable", "specification"])?;
                if fields.read::<Cow<'_, str>>("kind")? != "namedType" {
                    return Err(Error::Integrity("named-type response kind"));
                }
                let _: bool = fields.read("deletable")?;
                budget.charge(size_of::<TypeSpecification<'_>>() * 4)?;
                let specification = budget.specification(fields.raw("specification")?, 1)?;
                if named_types.insert(name, specification).is_some() {
                    return Err(Error::Integrity("duplicate captured named type"));
                }
            }
            Operation::Directory {
                class,
                domain,
                continue_after,
            } => {
                if phase != ReplayPhase::Directory {
                    return Err(Error::Integrity("directory lies outside capture discovery"));
                }
                if matches!(class, DirectoryClass::Domains) != domain.is_none() {
                    return Err(Error::Integrity(
                        "native directory class/domain scope differs",
                    ));
                }
                let fields = Fields::parse(envelope.result)?;
                fields.only(&["kind", "names", "more_follows", "continue_after"])?;
                if fields.read::<Cow<'_, str>>("kind")? != "directory" {
                    return Err(Error::Integrity("native directory response kind differs"));
                }
                let raw: RawList<'_, 65536> = fields.read("names")?;
                budget.charge(
                    raw.0
                        .len()
                        .checked_mul(size_of::<Cow<'_, str>>() + size_of::<&str>() + 80)
                        .ok_or(Error::Capacity("native directory page indices"))?,
                )?;
                let mut names = Vec::new();
                names
                    .try_reserve_exact(raw.0.len())
                    .map_err(|_| Error::Capacity("native directory page allocation"))?;
                for value in raw.0 {
                    budget.charge(value.get().len())?;
                    let name: Cow<'_, str> = serde_json::from_str(value.get())
                        .map_err(|_| Error::Integrity("native directory name is not a string"))?;
                    names.push(name);
                }
                budget.charge(size_of::<DirectoryRecord<'_>>() + 128)?;
                if let Some(domain) = domain {
                    domains.insert(domain.as_str());
                }
                directory_records
                    .try_reserve(1)
                    .map_err(|_| Error::Capacity("native directory records"))?;
                directory_records.push(DirectoryRecord {
                    class: *class,
                    domain: domain.as_deref(),
                    requested_after: continue_after.as_deref(),
                    names,
                    more_follows: fields.read("more_follows")?,
                    continue_after: fields.read("continue_after")?,
                });
            }
            Operation::VariableType { domain, item } => {
                if matches!(phase, ReplayPhase::Namespace | ReplayPhase::After) {
                    return Err(Error::Integrity("FCD type lies outside RCB witnesses"));
                }
                phase = ReplayPhase::Model;
                let parts = item.split('$').collect::<Vec<_>>();
                let [node, fc, object] = parts.as_slice() else {
                    return Err(Error::Integrity("captured type is not one exact FCD"));
                };
                let fc: FunctionalConstraint = fc
                    .parse()
                    .map_err(|_| Error::Integrity("captured type FC is unknown"))?;
                let response: TypeResult<'_> = serde_json::from_str(envelope.result.get())
                    .map_err(|_| {
                        Error::InvalidInput("IED did not provide every requested FCD type".into())
                    })?;
                if response.kind != "variableType" {
                    return Err(Error::Integrity("captured response is not a variable type"));
                }
                let TypeResult { specification, .. } = response;
                budget.charge(
                    size_of::<(
                        &str,
                        &str,
                        &str,
                        FunctionalConstraint,
                        TypeSpecification<'_>,
                    )>() * 2,
                )?;
                specifications.push((
                    domain.as_str(),
                    *node,
                    *object,
                    fc,
                    budget.specification(specification, 1)?,
                ));
            }
            Operation::NamespaceRead { variables }
            | Operation::HierarchyRead { variables }
            | Operation::ConfigurationRead { variables } => {
                if !matches!(phase, ReplayPhase::Model | ReplayPhase::Namespace) {
                    return Err(Error::Integrity(
                        "namespace read lies outside model witnesses",
                    ));
                }
                phase = ReplayPhase::Namespace;
                let fields = Fields::parse(envelope.result)?;
                fields.only(&["kind", "results"])?;
                if fields.read::<Cow<'_, str>>("kind")? != "read" {
                    return Err(Error::Integrity("namespace read response kind"));
                }
                let results: RawList<'_, 32> = fields.read("results")?;
                if results.0.len() != variables.len() {
                    return Err(Error::Integrity("namespace read result count"));
                }
                for (variable, result) in variables.iter().zip(results.0) {
                    let mut parts = variable.item.split('$');
                    let node = parts.next().ok_or(Error::Integrity("namespace LN"))?;
                    let fc = parts.next();
                    let object = parts.next().ok_or(Error::Integrity("namespace DO"))?;
                    let constraint = match &record.operation {
                        Operation::NamespaceRead { .. } if fc == Some("EX") => {
                            FunctionalConstraint::Ex
                        }
                        Operation::HierarchyRead { .. } if variable.item == "LLN0$SP$GrRef" => {
                            FunctionalConstraint::Sp
                        }
                        Operation::ConfigurationRead { .. } if fc == Some("CF") => {
                            FunctionalConstraint::Cf
                        }
                        _ => {
                            return Err(Error::Integrity(
                                "captured read role does not match its exact FCD",
                            ))
                        }
                    };
                    if parts.next().is_some() || node.is_empty() || object.is_empty() {
                        return Err(Error::Integrity(
                            "captured read request is not an exact FCD",
                        ));
                    }
                    let result = Fields::parse(result)?;
                    let kind: Cow<'_, str> = result.read("kind")?;
                    let value = match kind.as_ref() {
                        "success" => {
                            result.only(&["kind", "value"])?;
                            AccessResult::Success(budget.read_value(result.raw("value")?, 0)?)
                        }
                        "failure" => {
                            result.only(&["kind", "error"])?;
                            AccessResult::Failure(result.read::<i128>("error")?.into())
                        }
                        _ => return Err(Error::Integrity("namespace access-result kind")),
                    };
                    budget.charge(size_of::<((&str, &str, &str, u8), AccessResult<'_>)>() * 4)?;
                    if captured_reads
                        .insert(
                            (variable.domain.as_str(), node, object, constraint as u8),
                            value,
                        )
                        .is_some()
                    {
                        return Err(Error::Integrity("duplicate namespace read"));
                    }
                }
            }
            Operation::ReportType { domain, item } => {
                if !matches!(phase, ReplayPhase::Directory | ReplayPhase::Before) {
                    return Err(Error::Integrity("RCB type follows captured model"));
                }
                phase = ReplayPhase::Before;
                let identity = (domain.as_str(), item.as_str());
                if report_before.contains_key(&identity) || completed_reports.contains(&identity) {
                    return Err(Error::Integrity("RCB type follows captured value"));
                }
                let fields = Fields::parse(envelope.result)?;
                fields.only(&["kind", "deletable", "specification"])?;
                if fields.read::<Cow<'_, str>>("kind")? != "variableType" {
                    return Err(Error::Integrity("RCB type response kind"));
                }
                let _: bool = fields.read("deletable")?;
                budget.charge(size_of::<TypeSpecification<'_>>() * 4)?;
                let specification = budget.specification(fields.raw("specification")?, 1)?;
                if report_types
                    .insert((domain.as_str(), item.as_str()), specification)
                    .is_some()
                {
                    return Err(Error::Integrity("duplicate captured RCB type"));
                }
            }
            Operation::ReportRead {
                domain,
                item,
                phase: read_phase,
            } => {
                let mut parts = item.split('$');
                let node = parts.next().ok_or(Error::Integrity("RCB node"))?;
                let kind = match parts.next() {
                    Some("RP") => Kind::Unbuffered,
                    Some("BR") => Kind::Buffered,
                    _ => return Err(Error::Integrity("RCB native kind")),
                };
                let name = parts.next().ok_or(Error::Integrity("RCB name"))?;
                if parts.next().is_some() {
                    return Err(Error::Integrity("RCB scope"));
                }
                let identity = (domain.as_str(), item.as_str());
                if completed_reports.contains(&identity) {
                    return Err(Error::Integrity("duplicate completed RCB read"));
                }
                let fields = Fields::parse(envelope.result)?;
                fields.only(&["kind", "results"])?;
                if fields.read::<Cow<'_, str>>("kind")? != "read" {
                    return Err(Error::Integrity("RCB read response kind"));
                }
                let results: RawList<'_, 1> = fields.read("results")?;
                let [result] = results.0.as_slice() else {
                    return Err(Error::Integrity("RCB result count"));
                };
                let result = Fields::parse(result)?;
                result.only(&["kind", "value"])?;
                if result.read::<Cow<'_, str>>("kind")? != "success" {
                    return Err(Error::Integrity("RCB read access failed"));
                }
                let value = budget.read_value(result.raw("value")?, 0)?;
                match read_phase {
                    ReadPhase::Before => {
                        if phase != ReplayPhase::Before {
                            return Err(Error::Integrity("RCB before read follows captured model"));
                        }
                        let specification = report_types.remove(&identity).ok_or(
                            Error::Integrity("RCB before read has no complete captured type"),
                        )?;
                        budget.charge(size_of::<(TypeSpecification<'_>, Data<'_>)>() * 4)?;
                        if report_before
                            .insert(identity, (specification, value))
                            .is_some()
                        {
                            return Err(Error::Integrity("duplicate RCB before read"));
                        }
                        continue;
                    }
                    ReadPhase::After => phase = ReplayPhase::After,
                }
                let (specification, before) = report_before
                    .remove(&identity)
                    .ok_or(Error::Integrity("RCB after read lacks before witness"))?;
                budget.charge(size_of::<(&str, &str)>() * 4)?;
                completed_reports.insert(identity);
                budget.charge(
                    size_of::<(&str, &str, &str, Kind, TypeSpecification<'_>, Data<'_>)>() * 2,
                )?;
                reports.push((
                    domain.as_str(),
                    node,
                    name,
                    kind,
                    specification,
                    before,
                    value,
                ));
            }
            Operation::DataSetMembers { domain, item } => {
                if matches!(phase, ReplayPhase::Namespace | ReplayPhase::After) {
                    return Err(Error::Integrity(
                        "data-set members lie outside RCB witnesses",
                    ));
                }
                phase = ReplayPhase::Model;
                let mut parts = item.split('$');
                let node = parts
                    .next()
                    .ok_or(Error::Integrity("captured data set has no node"))?;
                let name = parts
                    .next()
                    .ok_or(Error::Integrity("captured data set has no name"))?;
                if parts.next().is_some() {
                    return Err(Error::Integrity("captured data set has ambiguous scope"));
                }
                let result: MemberResult<'_> = serde_json::from_str(envelope.result.get())
                    .map_err(|_| Error::Integrity("invalid captured native data set members"))?;
                if result.kind != "dataSetMembers" || result.members.len() > 65536 {
                    return Err(Error::Integrity(
                        "captured result is not a complete native data set",
                    ));
                }
                budget.charge(
                    result
                        .members
                        .len()
                        .checked_mul(size_of::<VariableDefinition<'_>>() * 2)
                        .ok_or(Error::Capacity("captured member descriptors"))?,
                )?;
                let mut members = Vec::new();
                members
                    .try_reserve_exact(result.members.len())
                    .map_err(|_| Error::Capacity("captured member allocation"))?;
                for member in result.members {
                    let alternate_access = member
                        .alternate_access
                        .map(|access| budget.access(access, 1))
                        .transpose()?;
                    members.push(VariableDefinition {
                        name: member.name.into(),
                        alternate_access,
                    });
                }
                budget.charge(
                    size_of::<(&str, &str, &str, bool, Vec<VariableDefinition<'_>>)>() * 2,
                )?;
                data_sets.push((domain.as_str(), node, name, result.deletable, members));
            }
        }
    }
    budget.charge(named_types.len() * size_of::<(ObjectName<'_>, NamedDefinition<'_, '_>)>())?;
    let names = named_types
        .keys()
        .map(|name| name.object())
        .collect::<Vec<_>>();
    let definitions = names
        .iter()
        .zip(named_types.values())
        .map(|(name, specification)| NamedDefinition {
            name,
            specification,
        })
        .collect::<Vec<_>>();
    let mut type_budget = DecodeBudget::new(SchemaLimits {
        max_items: 65536,
        max_allocation_bytes: budget.remaining,
        max_work: budget.remaining.saturating_mul(4),
        ..SchemaLimits::default()
    })
    .map_err(protocol_error)?;
    let resolver = TypeResolver::new(&definitions, &mut type_budget).map_err(protocol_error)?;
    for (_, _, _, kind, specification, before, after) in &reports {
        checkpoint().map_err(protocol_error)?;
        let resolved;
        let actual = if specification
            .named_references(64, &mut type_budget)
            .map_err(protocol_error)?
            .is_empty()
        {
            specification
        } else {
            resolved = resolver
                .resolve(specification, 64, &mut type_budget)
                .map_err(protocol_error)?;
            &resolved
        };
        let layout = Layout::from_type(*kind, actual).map_err(protocol_error)?;
        let before = layout.read(before).map_err(protocol_error)?;
        let after = layout.read(after).map_err(protocol_error)?;
        if !before.configuration_matches(&after) {
            return Err(Error::InvalidInput(
                "RCB configuration changed during engineering capture".into(),
            ));
        }
    }
    budget.charge(type_budget.usage().allocation_bytes)?;
    let mut directory_streams = BTreeMap::new();
    let mut directory_work =
        Work::new(maximum.saturating_mul(4), checkpoint).map_err(protocol_error)?;
    for page in &directory_records {
        directory_work
            .visit(page.domain.map_or(1, |name| name.len() + 1).saturating_mul(
                (usize::BITS - directory_streams.len().leading_zeros()) as usize + 2,
            ))
            .map_err(protocol_error)?;
        let key = (page.class, page.domain);
        let mut names: Vec<&str> = Vec::new();
        names
            .try_reserve_exact(page.names.len())
            .map_err(|_| Error::Capacity("native directory borrowed page allocation"))?;
        names.extend(page.names.iter().map(|name| -> &str { name.as_ref() }));
        let stream = match directory_streams.entry(key) {
            MapEntry::Occupied(entry) => entry.into_mut(),
            MapEntry::Vacant(entry) => {
                budget.charge(size_of::<DirectoryStream<'_>>() + 128)?;
                entry.insert(DirectoryStream::new(65536, budget.remaining).map_err(protocol_error)?)
            }
        };
        let before = stream.reserved_bytes();
        budget.charge(
            names
                .len()
                .checked_mul(80)
                .ok_or(Error::Capacity("native directory complete index"))?,
        )?;
        stream
            .accept(
                DirectoryPage {
                    requested_after: page.requested_after,
                    names: &names,
                    more_follows: page.more_follows,
                    continue_after: page.continue_after.as_deref(),
                },
                &mut directory_work,
            )
            .map_err(protocol_error)?;
        if stream.reserved_bytes().saturating_sub(before) > names.len().saturating_mul(80) {
            return Err(Error::Integrity(
                "native directory index reservation differs",
            ));
        }
    }
    for stream in directory_streams.values() {
        stream.finish(&mut directory_work).map_err(protocol_error)?;
    }
    let mut observed_roots = BTreeSet::new();
    for (domain, node, object, fc, _) in &specifications {
        directory_work
            .visit(
                (domain.len() + node.len() + object.len() + 1).saturating_mul(
                    (usize::BITS - observed_roots.len().leading_zeros()) as usize + 1,
                ),
            )
            .map_err(protocol_error)?;
        budget.charge(size_of::<(&str, &str, &str, u8)>() + 64)?;
        if !observed_roots.insert((*domain, *node, *object, *fc as u8)) {
            return Err(Error::Integrity("duplicate captured complete FCD type"));
        }
    }
    let mut directory_roots = BTreeSet::new();
    for ((class, domain), stream) in &directory_streams {
        if *class != DirectoryClass::Variables {
            continue;
        }
        let domain = domain.ok_or(Error::Integrity("variable directory has no domain"))?;
        for name in stream.names() {
            directory_work
                .visit(name.len() + domain.len() + 1)
                .map_err(protocol_error)?;
            if let DirectoryName::Fcd(root) =
                DirectoryName::try_from(name).map_err(protocol_error)?
            {
                let identity = (
                    domain,
                    root.logical_node,
                    root.object,
                    root.functional_constraint as u8,
                );
                directory_work
                    .visit(
                        (domain.len() + root.logical_node.len() + root.object.len() + 1)
                            .saturating_mul(
                                (usize::BITS - directory_roots.len().leading_zeros()) as usize
                                    + (usize::BITS - observed_roots.len().leading_zeros()) as usize
                                    + 3,
                            ),
                    )
                    .map_err(protocol_error)?;
                if !directory_roots.contains(&identity) {
                    budget.charge(size_of::<(&str, &str, &str, u8)>() + 64)?;
                    directory_roots.insert(identity);
                }
                if !observed_roots.contains(&identity) {
                    return Err(Error::Integrity(
                        "native variable directory lacks its complete FCD type",
                    ));
                }
            }
        }
    }
    for identity in &observed_roots {
        directory_work
            .visit(
                (identity.0.len() + identity.1.len() + identity.2.len() + 1).saturating_mul(
                    (usize::BITS - directory_roots.len().leading_zeros()) as usize
                        + (usize::BITS - directory_streams.len().leading_zeros()) as usize
                        + 2,
                ),
            )
            .map_err(protocol_error)?;
        if directory_streams.contains_key(&(DirectoryClass::Variables, Some(identity.0)))
            && !directory_roots.contains(identity)
        {
            return Err(Error::Integrity(
                "captured FCD type lies outside its complete variable directory",
            ));
        }
    }
    let requires_read = |node: &str, object: &str, fc: FunctionalConstraint| {
        fc == FunctionalConstraint::Ex
            || fc == FunctionalConstraint::Cf
            || (node == "LLN0" && object == "GrRef" && fc == FunctionalConstraint::Sp)
    };
    let expected_reads = specifications
        .iter()
        .filter(|(_, node, object, fc, _)| requires_read(node, object, *fc))
        .count();
    if expected_reads != captured_reads.len()
        || specifications.iter().any(|(domain, node, object, fc, _)| {
            requires_read(node, object, *fc)
                && !captured_reads.contains_key(&(*domain, *node, *object, *fc as u8))
        })
    {
        return Err(Error::Integrity(
            "captured passive FCD types lack complete matching read results",
        ));
    }
    budget.charge(
        specifications.len() * size_of::<observation::Fcd<'_, '_>>()
            + domains.len() * size_of::<&str>(),
    )?;
    let domains = domains.into_iter().collect::<Vec<_>>();
    let roots = specifications
        .iter()
        .map(
            |(domain, node, object, fc, specification)| observation::Fcd {
                domain,
                logical_node: node,
                object,
                functional_constraint: *fc,
                specification,
                read: captured_reads.get(&(*domain, *node, *object, *fc as u8)),
            },
        )
        .collect::<Vec<_>>();
    budget.charge(
        data_sets
            .len()
            .checked_mul(size_of::<observation::ObservedDataSet<'_, '_>>())
            .ok_or(Error::Capacity("captured data set headers"))?,
    )?;
    let data_sets = data_sets
        .iter()
        .map(
            |(domain, logical_node, name, deletable, members)| observation::ObservedDataSet {
                domain,
                logical_node,
                name,
                deletable: *deletable,
                members,
            },
        )
        .collect::<Vec<_>>();
    if !report_types.is_empty() || !report_before.is_empty() {
        return Err(Error::Integrity(
            "captured RCB lacks its complete actual value",
        ));
    }
    budget.charge(
        reports
            .len()
            .checked_mul(size_of::<observation::ObservedReport<'_, '_>>())
            .ok_or(Error::Capacity("RCB graph input"))?,
    )?;
    let reports = reports
        .iter()
        .map(
            |(domain, logical_node, name, kind, specification, _, value)| {
                observation::ObservedReport {
                    domain,
                    logical_node,
                    name,
                    kind: *kind,
                    specification,
                    value,
                }
            },
        )
        .collect::<Vec<_>>();
    budget.charge(
        directory_streams
            .len()
            .checked_mul(size_of::<observation::Variables<'_, '_>>())
            .ok_or(Error::Capacity("closed variable directory model input"))?,
    )?;
    let mut variable_directories = Vec::new();
    variable_directories
        .try_reserve_exact(directory_streams.len())
        .map_err(|_| Error::Capacity("closed variable directory model allocation"))?;
    for ((class, domain), stream) in &directory_streams {
        if *class == DirectoryClass::Variables {
            variable_directories.push(observation::Variables {
                domain: domain.ok_or(Error::Integrity("closed variable directory lacks domain"))?,
                stream,
            });
        }
    }
    checkpoint().map_err(protocol_error)?;
    let model = Model::from_observations(
        observation::Input {
            variable_directories: &variable_directories,
            named_types: &definitions,
            reports: &reports,
            data_sets: &data_sets,
            domains: &domains,
            fcds: &roots,
        },
        observation::Limits {
            max_bytes: budget.remaining,
            max_depth: 64,
            ..observation::Limits::default()
        },
    )
    .map_err(observation_error)?;
    checkpoint().map_err(protocol_error)?;
    Ok(model)
}

/// Native resource failure is host admission failure, not malformed input.
fn protocol_error(error: ProtocolError) -> Error {
    match error {
        ProtocolError::LimitExceeded { .. } | ProtocolError::AllocationFailed => {
            Error::Capacity("observed native decoding or type model")
        }
        ProtocolError::Cancelled => Error::Stopping,
        ProtocolError::DeadlineExceeded => Error::Deadline,
        other => Error::InvalidInput(other.to_string()),
    }
}

/// Preserve the graph owner's quota/allocation category through the HTTP error boundary.
fn observation_error(error: observation::Error) -> Error {
    match error {
        observation::Error::Limit(_) | observation::Error::Allocation => {
            Error::Capacity("observed engineering graph")
        }
        other => Error::InvalidInput(other.to_string()),
    }
}
