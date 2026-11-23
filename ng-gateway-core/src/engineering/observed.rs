//! Budgeted replay of host-captured wire types into the canonical protocol graph.

use super::capture::{Archive, DirectoryClass, Envelope, Operation, ReadPhase, TypeName};
use ng_gateway_error::engineering::EngineeringError;
use ng_gateway_models::domain::{engineering::AssetSource, ied_contract::CapturedDeclarations};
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
    fn parse(raw: &'a RawValue) -> Result<Self, EngineeringError> {
        serde_json::from_str(raw.get())
            .map_err(|_| EngineeringError::Integrity("invalid or repeated observed type fields"))
    }
    fn only(&self, names: &[&str]) -> Result<(), EngineeringError> {
        if self.0.len() != names.len() || !self.0.keys().all(|name| names.contains(&name.as_str()))
        {
            return Err(EngineeringError::Integrity(
                "observed type fields do not match its kind",
            ));
        }
        Ok(())
    }
    fn read<T: Deserialize<'a>>(&self, name: &str) -> Result<T, EngineeringError> {
        let raw = self.raw(name)?;
        serde_json::from_str(raw.get())
            .map_err(|_| EngineeringError::Integrity("invalid observed type field value"))
    }
    fn raw(&self, name: &str) -> Result<&'a RawValue, EngineeringError> {
        self.0.get(name).copied().ok_or(EngineeringError::Integrity(
            "observed type field is missing",
        ))
    }
}
struct Budget {
    remaining: usize,
    nodes: usize,
}
impl Budget {
    /// Reconstruct exact passive-read values; no declaration or calendar defaults are supplied.
    fn read_value<'a>(
        &mut self,
        raw: &'a RawValue,
        depth: usize,
    ) -> Result<Data<'a>, EngineeringError> {
        if depth > 64 || self.nodes >= 65536 {
            return Err(EngineeringError::Capacity("captured value depth or nodes"));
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
                        .ok_or(EngineeringError::Capacity("captured aggregate values"))?,
                )?;
                let mut data = Vec::new();
                data.try_reserve_exact(values.0.len())
                    .map_err(|_| EngineeringError::Capacity("captured value allocation"))?;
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
                                .map_err(|_| EngineeringError::Integrity("captured integer"))?,
                        )
                    }
                    "unsigned" => {
                        let value: Cow<'a, str> = fields.read("value")?;
                        Data::Unsigned(
                            value
                                .parse()
                                .map_err(|_| EngineeringError::Integrity("captured unsigned"))?,
                        )
                    }
                    _ => return Err(EngineeringError::Integrity("captured scalar kind")),
                })
            }
            "bitString" | "booleanArray" => {
                fields.only(&["kind", "hex", "unused_bits"])?;
                let hex: Cow<'a, str> = fields.read("hex")?;
                let bits =
                    BitStringValue::new(Cow::Owned(self.hex(&hex)?), fields.read("unused_bits")?)
                        .map_err(|_| EngineeringError::Integrity("captured bit string"))?;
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
                            .map_err(|_| EngineeringError::Integrity("captured binary32"))?,
                    ))),
                    "binary64" => Data::Float(FloatingPoint::Binary64(u64::from_be_bytes(
                        bytes
                            .as_slice()
                            .try_into()
                            .map_err(|_| EngineeringError::Integrity("captured binary64"))?,
                    ))),
                    "octetString" => Data::OctetString(Cow::Owned(bytes)),
                    "binaryTime" => {
                        Data::BinaryTime(match bytes.len() {
                            4 => {
                                BinaryTime::TimeOnly(bytes.as_slice().try_into().map_err(|_| {
                                    EngineeringError::Integrity("captured binary time")
                                })?)
                            }
                            6 => BinaryTime::TimeAndDate(bytes.as_slice().try_into().map_err(
                                |_| EngineeringError::Integrity("captured binary time"),
                            )?),
                            _ => {
                                return Err(EngineeringError::Integrity(
                                    "captured binary time length",
                                ))
                            }
                        })
                    }
                    "utcTime" => Data::UtcTime(
                        bytes
                            .as_slice()
                            .try_into()
                            .map_err(|_| EngineeringError::Integrity("captured UTC time"))?,
                    ),
                    "objectIdentifier" => {
                        let mut retention = ng_proto_iec61850::asn1::retention::Budget::new(
                            ng_proto_iec61850::asn1::retention::Limits {
                                max_depth: 64,
                                max_nodes: 65536,
                                max_bytes: self.remaining,
                            },
                        )
                        .map_err(|_| EngineeringError::Capacity("captured OID bytes"))?;
                        let oid = ObjectIdentifier::new(&bytes)
                            .and_then(|oid| oid.retain(&mut retention))
                            .map_err(|_| EngineeringError::Integrity("captured OID"))?;
                        self.charge(retention.used_bytes())?;
                        Data::ObjectIdentifier(oid)
                    }
                    _ => return Err(EngineeringError::Integrity("captured octet kind")),
                })
            }
            _ => Err(EngineeringError::Integrity(
                "unsupported captured data choice",
            )),
        }
    }

    fn hex(&mut self, value: &str) -> Result<Vec<u8>, EngineeringError> {
        if !value.len().is_multiple_of(2) || value.len() > 2 * 1024 * 1024 {
            return Err(EngineeringError::Integrity("invalid MMS octet encoding"));
        }
        self.charge(value.len())?;
        let mut bytes = Vec::new();
        bytes
            .try_reserve_exact(value.len() / 2)
            .map_err(|_| EngineeringError::Capacity("MMS octet allocation"))?;
        for pair in value.as_bytes().as_chunks::<2>().0.iter() {
            let pair = std::str::from_utf8(pair)
                .map_err(|_| EngineeringError::Integrity("invalid MMS hex octets"))?;
            bytes.push(
                u8::from_str_radix(pair, 16)
                    .map_err(|_| EngineeringError::Integrity("invalid MMS hex octets"))?,
            );
        }
        Ok(bytes)
    }

    fn access<'a>(
        &mut self,
        value: Access<'a>,
        depth: usize,
    ) -> Result<AlternateAccess<'a>, EngineeringError> {
        if depth > 64 || value.entries.is_empty() || value.entries.len() > 65536 {
            return Err(EngineeringError::Capacity(
                "captured native access depth or cardinality",
            ));
        }
        self.nodes = self
            .nodes
            .checked_add(value.entries.len())
            .filter(|nodes| *nodes <= 65536)
            .ok_or(EngineeringError::Capacity("captured native access nodes"))?;
        self.charge(
            value
                .entries
                .len()
                .checked_mul(size_of::<Entry<'_>>() * 2)
                .ok_or(EngineeringError::Capacity("captured access descriptors"))?,
        )?;
        let mut entries = Vec::new();
        entries
            .try_reserve_exact(value.entries.len())
            .map_err(|_| EngineeringError::Capacity("captured access allocation"))?;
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
    fn charge(&mut self, bytes: usize) -> Result<(), EngineeringError> {
        self.remaining = self
            .remaining
            .checked_sub(bytes)
            .ok_or(EngineeringError::Capacity("observed type descriptors"))?;
        Ok(())
    }
    fn specification<'a>(
        &mut self,
        raw: &'a RawValue,
        depth: usize,
    ) -> Result<TypeSpecification<'a>, EngineeringError> {
        if depth > 64 || self.nodes >= 65536 {
            return Err(EngineeringError::Capacity("observed type depth or nodes"));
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
                    return Err(EngineeringError::Capacity("observed type component count"));
                }
                self.charge(
                    components
                        .len()
                        .checked_mul(size_of::<TypeComponent<'_>>() * 2)
                        .ok_or(EngineeringError::Capacity("observed component descriptors"))?,
                )?;
                let mut parsed = Vec::new();
                parsed
                    .try_reserve_exact(components.len())
                    .map_err(|_| EngineeringError::Capacity("observed component allocation"))?;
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
            _ => return Err(EngineeringError::Integrity("unknown observed type kind")),
        };
        Ok(result)
    }
}

/// Extract original scoped dependencies with bounded scratch before another native query.
pub(super) fn named_references(
    response: &[u8],
    maximum: usize,
) -> Result<Vec<TypeName>, EngineeringError> {
    let envelope: Envelope<'_> = serde_json::from_slice(response)
        .map_err(|_| EngineeringError::Integrity("invalid type dependency envelope"))?;
    let fields = Fields::parse(envelope.result)?;
    fields.only(&["kind", "deletable", "specification"])?;
    if !matches!(
        fields.read::<Cow<'_, str>>("kind")?.as_ref(),
        "variableType" | "namedType"
    ) {
        return Err(EngineeringError::Integrity("type dependency response kind"));
    }
    let mut budget = Budget {
        remaining: maximum,
        nodes: 0,
    };
    budget.charge(
        response
            .len()
            .checked_mul(3)
            .ok_or(EngineeringError::Capacity("type dependency scratch"))?,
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
            .ok_or(EngineeringError::Capacity("named dependency descriptors"))?,
    )?;
    let mut result = Vec::new();
    result
        .try_reserve_exact(references.len())
        .map_err(|_| EngineeringError::Capacity("named dependency allocation"))?;
    let copy = |value: &str, budget: &mut Budget| -> Result<String, EngineeringError> {
        if value.is_empty()
            || value.len() > 255
            || !value.is_ascii()
            || value.bytes().any(|byte| byte.is_ascii_control())
        {
            return Err(EngineeringError::Integrity(
                "invalid scoped type dependency",
            ));
        }
        budget.charge(value.len())?;
        let mut text = String::new();
        text.try_reserve_exact(value.len())
            .map_err(|_| EngineeringError::Capacity("type dependency identifier"))?;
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

impl<'a> Archive<'a> {
    /// Decode one digest-verified original under admission and validate its complete provenance.
    fn decode(
        original: &'a [u8],
        metadata: &AssetSource,
        budget: &mut Budget,
    ) -> Result<Self, EngineeringError> {
        metadata.validate()?;
        let AssetSource::Mms {
            channel_id,
            configuration_revision,
            declarations,
            ..
        } = metadata
        else {
            return Err(EngineeringError::Integrity(
                "observed archive lacks captured provenance",
            ));
        };
        // Headers, owned declarations and borrowed record views are admitted before decoding.
        budget.charge(
            original
                .len()
                .checked_mul(3)
                .ok_or(EngineeringError::Capacity("observed replay scratch"))?,
        )?;
        let archive: Self = serde_json::from_slice(original)
            .map_err(|_| EngineeringError::Integrity("invalid captured source archive"))?;
        archive
            .declarations
            .validate(*channel_id, *configuration_revision)
            .map_err(|_| {
                EngineeringError::Integrity("captured documentary snapshot identity is invalid")
            })?;
        if ng_gateway_sdk::engineering::CapturedDeclarationProvenance::try_from(
            super::capture::DeclarationFacts(&archive.declarations),
        )? != *declarations
        {
            return Err(EngineeringError::Integrity(
                "captured documentary snapshot digest differs from provenance",
            ));
        }
        if archive.source != *metadata || archive.records.len() > 65536 {
            return Err(EngineeringError::Integrity(
                "observed source provenance or record count differs",
            ));
        }
        Ok(archive)
    }
}

/// Extract historical claims from this immutable original, never from the current channel contract.
pub(super) fn captured_declarations(
    original: &[u8],
    metadata: &AssetSource,
    maximum: usize,
) -> Result<CapturedDeclarations, EngineeringError> {
    let mut budget = Budget {
        remaining: maximum,
        nodes: 0,
    };
    Ok(Archive::decode(original, metadata, &mut budget)?.declarations)
}

pub(super) fn compile(
    original: &[u8],
    metadata: &AssetSource,
    maximum: usize,
) -> Result<Model, EngineeringError> {
    metadata.validate()?;
    let AssetSource::Mms {
        configuration_epoch,
        association_epoch,
        ..
    } = metadata
    else {
        return Err(EngineeringError::Integrity(
            "observed archive lacks captured provenance",
        ));
    };
    let mut budget = Budget {
        remaining: maximum,
        nodes: 0,
    };
    let archive = Archive::decode(original, metadata, &mut budget)?;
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
    for record in &archive.records {
        let envelope: Envelope<'_> = serde_json::from_str(record.response.get())
            .map_err(|_| EngineeringError::Integrity("invalid captured envelope"))?;
        if envelope.config_epoch != *configuration_epoch
            || envelope.session_epoch != *association_epoch
        {
            return Err(EngineeringError::Integrity(
                "observed source mixes associations",
            ));
        }
        match &record.operation {
            Operation::NamedType { name } => {
                if matches!(phase, ReplayPhase::Namespace | ReplayPhase::After) {
                    return Err(EngineeringError::Integrity(
                        "named definition lies outside RCB witnesses",
                    ));
                }
                let fields = Fields::parse(envelope.result)?;
                fields.only(&["kind", "deletable", "specification"])?;
                if fields.read::<Cow<'_, str>>("kind")? != "namedType" {
                    return Err(EngineeringError::Integrity("named-type response kind"));
                }
                let _: bool = fields.read("deletable")?;
                budget.charge(size_of::<TypeSpecification<'_>>() * 4)?;
                let specification = budget.specification(fields.raw("specification")?, 1)?;
                if named_types.insert(name, specification).is_some() {
                    return Err(EngineeringError::Integrity("duplicate captured named type"));
                }
            }
            Operation::Directory {
                class,
                domain,
                continue_after,
            } => {
                if phase != ReplayPhase::Directory {
                    return Err(EngineeringError::Integrity(
                        "directory lies outside capture discovery",
                    ));
                }
                if matches!(class, DirectoryClass::Domains) != domain.is_none() {
                    return Err(EngineeringError::Integrity(
                        "native directory class/domain scope differs",
                    ));
                }
                let fields = Fields::parse(envelope.result)?;
                fields.only(&["kind", "names", "more_follows", "continue_after"])?;
                if fields.read::<Cow<'_, str>>("kind")? != "directory" {
                    return Err(EngineeringError::Integrity(
                        "native directory response kind differs",
                    ));
                }
                let raw: RawList<'_, 65536> = fields.read("names")?;
                budget.charge(
                    raw.0
                        .len()
                        .checked_mul(size_of::<Cow<'_, str>>() + size_of::<&str>() + 80)
                        .ok_or(EngineeringError::Capacity("native directory page indices"))?,
                )?;
                let mut names = Vec::new();
                names
                    .try_reserve_exact(raw.0.len())
                    .map_err(|_| EngineeringError::Capacity("native directory page allocation"))?;
                for value in raw.0 {
                    budget.charge(value.get().len())?;
                    let name: Cow<'_, str> = serde_json::from_str(value.get()).map_err(|_| {
                        EngineeringError::Integrity("native directory name is not a string")
                    })?;
                    names.push(name);
                }
                budget.charge(size_of::<DirectoryRecord<'_>>() + 128)?;
                if let Some(domain) = domain {
                    domains.insert(domain.as_str());
                }
                directory_records
                    .try_reserve(1)
                    .map_err(|_| EngineeringError::Capacity("native directory records"))?;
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
                    return Err(EngineeringError::Integrity(
                        "FCD type lies outside RCB witnesses",
                    ));
                }
                phase = ReplayPhase::Model;
                let parts = item.split('$').collect::<Vec<_>>();
                let [node, fc, object] = parts.as_slice() else {
                    return Err(EngineeringError::Integrity(
                        "captured type is not one exact FCD",
                    ));
                };
                let fc: FunctionalConstraint = fc
                    .parse()
                    .map_err(|_| EngineeringError::Integrity("captured type FC is unknown"))?;
                let response: TypeResult<'_> = serde_json::from_str(envelope.result.get())
                    .map_err(|_| {
                        EngineeringError::InvalidInput(
                            "IED did not provide every requested FCD type".into(),
                        )
                    })?;
                if response.kind != "variableType" {
                    return Err(EngineeringError::Integrity(
                        "captured response is not a variable type",
                    ));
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
                    return Err(EngineeringError::Integrity(
                        "namespace read lies outside model witnesses",
                    ));
                }
                phase = ReplayPhase::Namespace;
                let fields = Fields::parse(envelope.result)?;
                fields.only(&["kind", "results"])?;
                if fields.read::<Cow<'_, str>>("kind")? != "read" {
                    return Err(EngineeringError::Integrity("namespace read response kind"));
                }
                let results: RawList<'_, 32> = fields.read("results")?;
                if results.0.len() != variables.len() {
                    return Err(EngineeringError::Integrity("namespace read result count"));
                }
                for (variable, result) in variables.iter().zip(results.0) {
                    let mut parts = variable.item.split('$');
                    let node = parts
                        .next()
                        .ok_or(EngineeringError::Integrity("namespace LN"))?;
                    let fc = parts.next();
                    let object = parts
                        .next()
                        .ok_or(EngineeringError::Integrity("namespace DO"))?;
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
                            return Err(EngineeringError::Integrity(
                                "captured read role does not match its exact FCD",
                            ))
                        }
                    };
                    if parts.next().is_some() || node.is_empty() || object.is_empty() {
                        return Err(EngineeringError::Integrity(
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
                        _ => {
                            return Err(EngineeringError::Integrity("namespace access-result kind"))
                        }
                    };
                    budget.charge(size_of::<((&str, &str, &str, u8), AccessResult<'_>)>() * 4)?;
                    if captured_reads
                        .insert(
                            (variable.domain.as_str(), node, object, constraint as u8),
                            value,
                        )
                        .is_some()
                    {
                        return Err(EngineeringError::Integrity("duplicate namespace read"));
                    }
                }
            }
            Operation::ReportType { domain, item } => {
                if !matches!(phase, ReplayPhase::Directory | ReplayPhase::Before) {
                    return Err(EngineeringError::Integrity(
                        "RCB type follows captured model",
                    ));
                }
                phase = ReplayPhase::Before;
                let identity = (domain.as_str(), item.as_str());
                if report_before.contains_key(&identity) || completed_reports.contains(&identity) {
                    return Err(EngineeringError::Integrity(
                        "RCB type follows captured value",
                    ));
                }
                let fields = Fields::parse(envelope.result)?;
                fields.only(&["kind", "deletable", "specification"])?;
                if fields.read::<Cow<'_, str>>("kind")? != "variableType" {
                    return Err(EngineeringError::Integrity("RCB type response kind"));
                }
                let _: bool = fields.read("deletable")?;
                budget.charge(size_of::<TypeSpecification<'_>>() * 4)?;
                let specification = budget.specification(fields.raw("specification")?, 1)?;
                if report_types
                    .insert((domain.as_str(), item.as_str()), specification)
                    .is_some()
                {
                    return Err(EngineeringError::Integrity("duplicate captured RCB type"));
                }
            }
            Operation::ReportRead {
                domain,
                item,
                phase: read_phase,
            } => {
                let mut parts = item.split('$');
                let node = parts
                    .next()
                    .ok_or(EngineeringError::Integrity("RCB node"))?;
                let kind = match parts.next() {
                    Some("RP") => Kind::Unbuffered,
                    Some("BR") => Kind::Buffered,
                    _ => return Err(EngineeringError::Integrity("RCB native kind")),
                };
                let name = parts
                    .next()
                    .ok_or(EngineeringError::Integrity("RCB name"))?;
                if parts.next().is_some() {
                    return Err(EngineeringError::Integrity("RCB scope"));
                }
                let identity = (domain.as_str(), item.as_str());
                if completed_reports.contains(&identity) {
                    return Err(EngineeringError::Integrity("duplicate completed RCB read"));
                }
                let fields = Fields::parse(envelope.result)?;
                fields.only(&["kind", "results"])?;
                if fields.read::<Cow<'_, str>>("kind")? != "read" {
                    return Err(EngineeringError::Integrity("RCB read response kind"));
                }
                let results: RawList<'_, 1> = fields.read("results")?;
                let [result] = results.0.as_slice() else {
                    return Err(EngineeringError::Integrity("RCB result count"));
                };
                let result = Fields::parse(result)?;
                result.only(&["kind", "value"])?;
                if result.read::<Cow<'_, str>>("kind")? != "success" {
                    return Err(EngineeringError::Integrity("RCB read access failed"));
                }
                let value = budget.read_value(result.raw("value")?, 0)?;
                match read_phase {
                    ReadPhase::Before => {
                        if phase != ReplayPhase::Before {
                            return Err(EngineeringError::Integrity(
                                "RCB before read follows captured model",
                            ));
                        }
                        let specification =
                            report_types
                                .remove(&identity)
                                .ok_or(EngineeringError::Integrity(
                                    "RCB before read has no complete captured type",
                                ))?;
                        budget.charge(size_of::<(TypeSpecification<'_>, Data<'_>)>() * 4)?;
                        if report_before
                            .insert(identity, (specification, value))
                            .is_some()
                        {
                            return Err(EngineeringError::Integrity("duplicate RCB before read"));
                        }
                        continue;
                    }
                    ReadPhase::After => phase = ReplayPhase::After,
                }
                let (specification, before) =
                    report_before
                        .remove(&identity)
                        .ok_or(EngineeringError::Integrity(
                            "RCB after read lacks before witness",
                        ))?;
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
                    return Err(EngineeringError::Integrity(
                        "data-set members lie outside RCB witnesses",
                    ));
                }
                phase = ReplayPhase::Model;
                let mut parts = item.split('$');
                let node = parts
                    .next()
                    .ok_or(EngineeringError::Integrity("captured data set has no node"))?;
                let name = parts
                    .next()
                    .ok_or(EngineeringError::Integrity("captured data set has no name"))?;
                if parts.next().is_some() {
                    return Err(EngineeringError::Integrity(
                        "captured data set has ambiguous scope",
                    ));
                }
                let result: MemberResult<'_> = serde_json::from_str(envelope.result.get())
                    .map_err(|_| {
                        EngineeringError::Integrity("invalid captured native data set members")
                    })?;
                if result.kind != "dataSetMembers" || result.members.len() > 65536 {
                    return Err(EngineeringError::Integrity(
                        "captured result is not a complete native data set",
                    ));
                }
                budget.charge(
                    result
                        .members
                        .len()
                        .checked_mul(size_of::<VariableDefinition<'_>>() * 2)
                        .ok_or(EngineeringError::Capacity("captured member descriptors"))?,
                )?;
                let mut members = Vec::new();
                members
                    .try_reserve_exact(result.members.len())
                    .map_err(|_| EngineeringError::Capacity("captured member allocation"))?;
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
            return Err(EngineeringError::InvalidInput(
                "RCB configuration changed during engineering capture".into(),
            ));
        }
    }
    budget.charge(type_budget.usage().allocation_bytes)?;
    let mut directory_streams = BTreeMap::new();
    let mut directory_checkpoint = || Ok(());
    let mut directory_work =
        Work::new(maximum.saturating_mul(4), &mut directory_checkpoint).map_err(protocol_error)?;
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
            .map_err(|_| EngineeringError::Capacity("native directory borrowed page allocation"))?;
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
                .ok_or(EngineeringError::Capacity(
                    "native directory complete index",
                ))?,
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
            return Err(EngineeringError::Integrity(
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
            return Err(EngineeringError::Integrity(
                "duplicate captured complete FCD type",
            ));
        }
    }
    let mut directory_roots = BTreeSet::new();
    for ((class, domain), stream) in &directory_streams {
        if *class != DirectoryClass::Variables {
            continue;
        }
        let domain = domain.ok_or(EngineeringError::Integrity(
            "variable directory has no domain",
        ))?;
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
                    return Err(EngineeringError::Integrity(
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
            return Err(EngineeringError::Integrity(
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
        return Err(EngineeringError::Integrity(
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
            .ok_or(EngineeringError::Capacity("captured data set headers"))?,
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
        return Err(EngineeringError::Integrity(
            "captured RCB lacks its complete actual value",
        ));
    }
    budget.charge(
        reports
            .len()
            .checked_mul(size_of::<observation::ObservedReport<'_, '_>>())
            .ok_or(EngineeringError::Capacity("RCB graph input"))?,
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
            .ok_or(EngineeringError::Capacity(
                "closed variable directory model input",
            ))?,
    )?;
    let mut variable_directories = Vec::new();
    variable_directories
        .try_reserve_exact(directory_streams.len())
        .map_err(|_| EngineeringError::Capacity("closed variable directory model allocation"))?;
    for ((class, domain), stream) in &directory_streams {
        if *class == DirectoryClass::Variables {
            variable_directories.push(observation::Variables {
                domain: domain.ok_or(EngineeringError::Integrity(
                    "closed variable directory lacks domain",
                ))?,
                stream,
            });
        }
    }
    Model::from_observations(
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
    .map_err(observation_error)
}

/// Native resource failure is host admission failure, not malformed input.
fn protocol_error(error: ProtocolError) -> EngineeringError {
    match error {
        ProtocolError::LimitExceeded { .. } | ProtocolError::AllocationFailed => {
            EngineeringError::Capacity("observed native decoding or type model")
        }
        ProtocolError::Cancelled => EngineeringError::Stopping,
        ProtocolError::DeadlineExceeded => EngineeringError::Deadline,
        other => EngineeringError::InvalidInput(other.to_string()),
    }
}

/// Preserve the graph owner's quota/allocation category through the HTTP error boundary.
fn observation_error(error: observation::Error) -> EngineeringError {
    match error {
        observation::Error::Limit(_) | observation::Error::Allocation => {
            EngineeringError::Capacity("observed engineering graph")
        }
        other => EngineeringError::InvalidInput(other.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::compile;
    use chrono::Utc;
    use ng_gateway_error::{engineering::EngineeringError, web::WebError, NGError};
    use ng_gateway_models::domain::{
        engineering::AssetSource,
        engineering_publication::EngineeringPublicationRecord,
        ied_contract::{CapturedContract, CapturedDeclarations},
    };
    use ng_gateway_sdk::engineering::declarations::{DocumentReference, DocumentRole, IedContract};
    use ng_gateway_sdk::engineering::{AssetDigest, CapturedDeclarationProvenance};
    use ng_proto_iec61850::{
        engineering::FunctionalConstraint,
        mms::data::{AccessResult, Data},
    };
    use serde_json::json;
    use std::error::Error;
    use uuid::Uuid;

    fn fixture() -> Result<(Vec<u8>, AssetSource), Box<dyn Error>> {
        let now = Utc::now();
        let source = AssetSource::Mms {
            declarations: ng_gateway_sdk::engineering::CapturedDeclarationProvenance::Unrecorded {},
            channel_id: 1,
            configuration_revision: "1".parse()?,
            capture_id: Uuid::new_v4(),
            configuration_epoch: "4".into(),
            association_epoch: "7".into(),
            started_at: now,
            completed_at: now,
        };
        let bytes = serde_json::to_vec(
            &json!({"source":source,"declarations":{"kind":"unrecorded"},"records":[
                {"operation":{"kind":"directory","class":"variables","domain":"PlantDomain","continue_after":null},"response":{"config_epoch":"4","session_epoch":"7","result":{"kind":"directory","names":["GGIO1$ST$Ind"],"more_follows":false,"continue_after":null}}},
                {"operation":{"kind":"variableType","domain":"PlantDomain","item":"GGIO1$ST$Ind"},"response":{"config_epoch":"4","session_epoch":"7","result":{"kind":"variableType","deletable":false,"specification":{"kind":"structure","packed":true,"components":[
                    {"name":"stVal","specification":{"kind":"boolean"}},
                    {"name":"q","specification":{"kind":"bitString","length":-13}},
                    {"name":"t","specification":{"kind":"utcTime"}}
                ]}}}}
            ]}),
        )?;
        Ok((bytes, source))
    }

    /// A digest-bound archive still must prove complete native directory pagination and type coverage.
    #[test]
    fn captured_directory_replay_rejects_unterminated_pages_and_missing_fcd_types(
    ) -> Result<(), Box<dyn Error>> {
        let (bytes, source) = fixture()?;
        let original: serde_json::Value = serde_json::from_slice(&bytes)?;
        for defect in ["unfinished", "continuation", "missing-type"] {
            let mut changed = original.clone();
            let record = &mut changed["records"][0];
            match defect {
                "unfinished" => {
                    record["response"]["result"]["more_follows"] = json!(true);
                    record["response"]["result"]["continue_after"] = json!("GGIO1$ST$Ind");
                }
                "continuation" => record["operation"]["continue_after"] = json!("foreign"),
                "missing-type" => {
                    record["response"]["result"]["names"] = json!(["GGIO1$EX$Ind", "GGIO1$ST$Ind"])
                }
                _ => return Err("unknown directory test defect".into()),
            }
            assert!(
                compile(&serde_json::to_vec(&changed)?, &source, 8 * 1024 * 1024).is_err(),
                "captured directory defect accepted: {defect}"
            );
        }
        Ok(())
    }
    #[test]
    fn captured_replay_preserves_native_types_without_guessing_nameplates(
    ) -> Result<(), Box<dyn Error>> {
        let (bytes, source) = fixture()?;
        let model = compile(&bytes, &source, 8 * 1024 * 1024)?;
        let server = &model.servers()[0];
        assert_eq!(server.ied_name, None);
        assert!(server.access_points.is_empty());
        let device = server.device("PlantDomain").ok_or("domain")?;
        assert_eq!(device.declared_instance, None);
        let node = device.node("GGIO1").ok_or("LN")?;
        assert_eq!(node.declared_class, None);
        assert_eq!(node.object("Ind").ok_or("DO")?.children.len(), 3);
        assert!(matches!(
            compile(&bytes, &source, 1024),
            Err(EngineeringError::Capacity(_))
        ));
        Ok(())
    }

    /// Hierarchy and namespace reads retain separate FC identities and require complete matching types.
    #[test]
    fn captured_hierarchy_reads_preserve_grref_without_cross_fc_or_partial_archive_acceptance(
    ) -> Result<(), Box<dyn Error>> {
        let (bytes, source) = fixture()?;
        let mut archive: serde_json::Value = serde_json::from_slice(&bytes)?;
        archive["records"][0]["response"]["result"]["names"] =
            json!(["GGIO1$ST$Ind", "LLN0$EX$GrRef", "LLN0$SP$GrRef"]);
        let records = archive["records"].as_array_mut().ok_or("archive records")?;
        for (item, field, length) in [
            ("LLN0$EX$GrRef", "dataNs", -255),
            ("LLN0$SP$GrRef", "setSrcRef", -129),
        ] {
            records.push(json!({"operation":{"kind":"variableType","domain":"PlantDomain","item":item},"response":{"config_epoch":"4","session_epoch":"7","result":{"kind":"variableType","deletable":false,"specification":{"kind":"structure","packed":false,"components":[{"name":field,"specification":{"kind":"visibleString","length":length}}]}}}}));
        }
        for (kind, item, value) in [
            ("namespaceRead", "LLN0$EX$GrRef", "Vendor:2020A"),
            ("hierarchyRead", "LLN0$SP$GrRef", "ParentDomain"),
        ] {
            records.push(json!({"operation":{"kind":kind,"variables":[{"domain":"PlantDomain","item":item}]},"response":{"config_epoch":"4","session_epoch":"7","result":{"kind":"read","results":[{"kind":"success","value":{"kind":"structure","values":[{"kind":"visibleString","value":value}]}}]}}}));
        }
        let model = compile(&serde_json::to_vec(&archive)?, &source, 8 * 1024 * 1024)?;
        let object = model.servers()[0]
            .device("PlantDomain")
            .ok_or("domain")?
            .node("LLN0")
            .ok_or("LLN0")?
            .object("GrRef")
            .ok_or("GrRef")?;
        assert_eq!(object.observed_reads.len(), 2);
        for (fc, value) in [
            (FunctionalConstraint::Ex, "Vendor:2020A"),
            (FunctionalConstraint::Sp, "ParentDomain"),
        ] {
            let read = object
                .observed_reads
                .iter()
                .find(|read| read.functional_constraint == fc)
                .ok_or("exact FC read absent")?;
            assert!(
                matches!(&read.result, AccessResult::Success(Data::Structure(fields)) if matches!(fields.as_slice(), [Data::VisibleString(actual)] if &**actual==value))
            );
        }
        let source_records = archive["records"].as_array().ok_or("records")?;
        let hierarchy = source_records
            .last()
            .ok_or("hierarchy read absent")?
            .clone();
        for defect in [
            "missing",
            "duplicate",
            "foreign-role",
            "wrong-FC",
            "extra-path",
            "wrong-count",
        ] {
            let mut changed = archive.clone();
            let records = changed["records"].as_array_mut().ok_or("records")?;
            match defect {
                "missing" => {
                    records.pop();
                }
                "duplicate" => records.push(hierarchy.clone()),
                "foreign-role" => {
                    records.last_mut().ok_or("read")?["operation"]["kind"] = "namespaceRead".into()
                }
                "wrong-FC" => {
                    records.last_mut().ok_or("read")?["operation"]["variables"][0]["item"] =
                        "LLN0$CF$GrRef".into()
                }
                "extra-path" => {
                    records.last_mut().ok_or("read")?["operation"]["variables"][0]["item"] =
                        "LLN0$SP$GrRef$setSrcRef".into()
                }
                _ => records.last_mut().ok_or("read")?["response"]["result"]["results"] = json!([]),
            }
            assert!(
                compile(&serde_json::to_vec(&changed)?, &source, 8 * 1024 * 1024).is_err(),
                "hierarchy defect accepted: {defect}"
            );
        }
        let mut failed = archive.clone();
        failed["records"]
            .as_array_mut()
            .ok_or("records")?
            .last_mut()
            .ok_or("read")?["response"]["result"]["results"] =
            json!([{"kind":"failure","error":3}]);
        let model = compile(&serde_json::to_vec(&failed)?, &source, 8 * 1024 * 1024)?;
        assert!(model.servers()[0]
            .device("PlantDomain")
            .ok_or("domain")?
            .node("LLN0")
            .ok_or("LN")?
            .object("GrRef")
            .ok_or("DO")?
            .observed_reads
            .iter()
            .any(
                |read| read.functional_constraint == FunctionalConstraint::Sp
                    && matches!(read.result, AccessResult::Failure(_))
            ));
        Ok(())
    }

    /// Actual CF values retain native order and cannot borrow EX/ST or another capture role.
    #[test]
    fn captured_configuration_reads_require_complete_cf_and_retain_control_model_values(
    ) -> Result<(), Box<dyn Error>> {
        let (bytes, source) = fixture()?;
        let mut archive: serde_json::Value = serde_json::from_slice(&bytes)?;
        archive["records"][0]["response"]["result"]["names"] =
            json!(["GGIO1$CF$Ind", "GGIO1$ST$Ind"]);
        let records = archive["records"].as_array_mut().ok_or("records")?;
        records.push(json!({"operation":{"kind":"variableType","domain":"PlantDomain","item":"GGIO1$CF$Ind"},"response":{"config_epoch":"4","session_epoch":"7","result":{"kind":"variableType","deletable":false,"specification":{"kind":"structure","packed":false,"components":[{"name":"sboTimeout","specification":{"kind":"unsigned","width":32}},{"name":"ctlModel","specification":{"kind":"integer","width":32}}]}}}}));
        records.push(json!({"operation":{"kind":"configurationRead","variables":[{"domain":"PlantDomain","item":"GGIO1$CF$Ind"}]},"response":{"config_epoch":"4","session_epoch":"7","result":{"kind":"read","results":[{"kind":"success","value":{"kind":"structure","values":[{"kind":"unsigned","value":"1000"},{"kind":"integer","value":"4"}]}}]}}}));
        let model = compile(&serde_json::to_vec(&archive)?, &source, 8 * 1024 * 1024)?;
        let object = model.servers()[0]
            .device("PlantDomain")
            .ok_or("domain")?
            .node("GGIO1")
            .ok_or("LN")?
            .object("Ind")
            .ok_or("DO")?;
        assert_eq!(object.observed_reads.len(), 1);
        let read = &object.observed_reads[0];
        assert_eq!(read.functional_constraint, FunctionalConstraint::Cf);
        assert!(
            matches!(&read.result,AccessResult::Success(Data::Structure(values)) if matches!(values.as_slice(),[Data::Unsigned(1000),Data::Integer(4)]))
        );
        let original = archive["records"]
            .as_array()
            .ok_or("records")?
            .last()
            .ok_or("CF read")?
            .clone();
        for defect in [
            "missing",
            "duplicate",
            "foreign-role",
            "wrong-FC",
            "extra-path",
            "wrong-count",
            "wrong-epoch",
        ] {
            let mut changed = archive.clone();
            let records = changed["records"].as_array_mut().ok_or("records")?;
            match defect {
                "missing" => {
                    records.pop();
                }
                "duplicate" => records.push(original.clone()),
                "foreign-role" => {
                    records.last_mut().ok_or("read")?["operation"]["kind"] = "namespaceRead".into()
                }
                "wrong-FC" => {
                    records.last_mut().ok_or("read")?["operation"]["variables"][0]["item"] =
                        "GGIO1$ST$Ind".into()
                }
                "extra-path" => {
                    records.last_mut().ok_or("read")?["operation"]["variables"][0]["item"] =
                        "GGIO1$CF$Ind$ctlModel".into()
                }
                "wrong-epoch" => {
                    records.last_mut().ok_or("read")?["response"]["session_epoch"] = "8".into()
                }
                _ => records.last_mut().ok_or("read")?["response"]["result"]["results"] = json!([]),
            }
            assert!(
                compile(&serde_json::to_vec(&changed)?, &source, 8 * 1024 * 1024).is_err(),
                "configuration defect accepted: {defect}"
            );
        }
        let mut failed = archive;
        failed["records"]
            .as_array_mut()
            .ok_or("records")?
            .last_mut()
            .ok_or("read")?["response"]["result"]["results"] =
            json!([{"kind":"failure","error":3}]);
        let model = compile(&serde_json::to_vec(&failed)?, &source, 8 * 1024 * 1024)?;
        assert!(model.servers()[0]
            .device("PlantDomain")
            .ok_or("domain")?
            .node("GGIO1")
            .ok_or("LN")?
            .object("Ind")
            .ok_or("DO")?
            .observed_reads
            .iter()
            .any(
                |read| read.functional_constraint == FunctionalConstraint::Cf
                    && matches!(read.result, AccessResult::Failure(_))
            ));
        Ok(())
    }

    #[test]
    fn namespace_read_belongs_only_to_its_exact_ex_fcd_when_other_constraints_share_the_do(
    ) -> Result<(), Box<dyn Error>> {
        let (bytes, source) = fixture()?;
        let mut archive: serde_json::Value = serde_json::from_slice(&bytes)?;
        archive["records"][0]["response"]["result"]["names"] =
            json!(["GGIO1$EX$Ind", "GGIO1$ST$Ind"]);
        let records = archive["records"].as_array_mut().ok_or("archive records")?;
        records.push(json!({"operation":{"kind":"variableType","domain":"PlantDomain","item":"GGIO1$EX$Ind"},"response":{"config_epoch":"4","session_epoch":"7","result":{"kind":"variableType","deletable":false,"specification":{"kind":"structure","packed":false,"components":[{"name":"dataNs","specification":{"kind":"visibleString","length":-255}}]}}}}));
        records.push(json!({"operation":{"kind":"namespaceRead","variables":[{"domain":"PlantDomain","item":"GGIO1$EX$Ind"}]},"response":{"config_epoch":"4","session_epoch":"7","result":{"kind":"read","results":[{"kind":"success","value":{"kind":"structure","values":[{"kind":"visibleString","value":"ActualData:2007B"}]}}]}}}));
        let model = compile(&serde_json::to_vec(&archive)?, &source, 8 * 1024 * 1024)?;
        let object = model.servers()[0]
            .device("PlantDomain")
            .ok_or("domain")?
            .node("GGIO1")
            .ok_or("node")?
            .object("Ind")
            .ok_or("object")?;
        assert_eq!(object.observed_reads.len(), 1);
        assert_eq!(
            object.observed_reads[0].functional_constraint,
            ng_proto_iec61850::engineering::FunctionalConstraint::Ex
        );
        assert!(object.has_constraint(ng_proto_iec61850::engineering::FunctionalConstraint::St));
        assert!(object.has_constraint(ng_proto_iec61850::engineering::FunctionalConstraint::Ex));
        assert!(object.default_values.is_empty());
        Ok(())
    }

    #[test]
    fn real_observed_graph_exhaustion_keeps_capacity_and_http_429() -> Result<(), Box<dyn Error>> {
        let (bytes, source) = fixture()?;
        let start = bytes
            .len()
            .checked_mul(3)
            .ok_or("fixture scratch overflow")?;
        let mut witnessed = false;
        for maximum in (start..start + 16384).step_by(32) {
            if let Err(error @ EngineeringError::Capacity("observed engineering graph")) =
                compile(&bytes, &source, maximum)
            {
                let web = WebError::from(NGError::Engineering(error));
                assert!(matches!(web, WebError::TooManyRequests));
                witnessed = true;
                break;
            }
        }
        assert!(
            witnessed,
            "actual reconstructed graph quota must reach the HTTP resource boundary"
        );
        assert!(compile(&bytes, &source, 8 * 1024 * 1024).is_ok());
        Ok(())
    }

    #[test]
    fn complete_documentary_snapshot_is_digest_bound_and_keeps_catalog_provenance_compact(
    ) -> Result<(), Box<dyn Error>> {
        let (bytes, mut source) = fixture()?;
        let claims = CapturedDeclarations::Published {
            snapshot: Box::new(CapturedContract {
                publication: EngineeringPublicationRecord {
                    channel_id: 1,
                    desired_revision: "1".into(),
                    base_revision: None,
                    source_digest: AssetDigest::from([2; 32]),
                    preview_digest: AssetDigest::from([3; 32]),
                    published_by: "user:1".into(),
                    created_at: Utc::now(),
                },
                contract: IedContract {
                    substitution: vec![],
                    manufacturer: Some("Claimed vendor".into()),
                    model: None,
                    firmware: Some("claim-v1".into()),
                    domains: vec!["PlantDomain".into()],
                    documents: (1..=32)
                        .map(|index| DocumentReference {
                            digest: AssetDigest::from([index; 32]),
                            roles: vec![DocumentRole::VendorDocumentation],
                            label: "Documentary label".repeat(12),
                            locator: Some("Clause locator".repeat(12)),
                        })
                        .collect(),
                    parts: vec![],
                },
            }),
        };
        claims.validate(1, "1".parse()?)?;
        let AssetSource::Mms { declarations, .. } = &mut source else {
            return Err("source kind".into());
        };
        *declarations = CapturedDeclarationProvenance::try_from(
            super::super::capture::DeclarationFacts(&claims),
        )?;
        assert!(serde_json::to_vec(&source)?.len() < 4096);
        let mut archive: serde_json::Value = serde_json::from_slice(&bytes)?;
        archive["source"] = serde_json::to_value(&source)?;
        archive["declarations"] = serde_json::to_value(&claims)?;
        let original = serde_json::to_vec(&archive)?;
        assert!(original.len() > 4096);
        assert!(compile(&original, &source, 8 * 1024 * 1024).is_ok());
        archive["declarations"]["snapshot"]["contract"]["firmware"] = json!("claim-v2");
        assert!(matches!(
            compile(&serde_json::to_vec(&archive)?, &source, 8 * 1024 * 1024),
            Err(EngineeringError::Integrity(
                "captured documentary snapshot digest differs from provenance"
            ))
        ));
        let mut missing: serde_json::Value = serde_json::from_slice(&original)?;
        missing
            .as_object_mut()
            .ok_or("archive object")?
            .remove("declarations");
        assert!(matches!(
            compile(&serde_json::to_vec(&missing)?, &source, 8 * 1024 * 1024),
            Err(EngineeringError::Integrity(_))
        ));
        Ok(())
    }
    #[test]
    fn provenance_epoch_or_final_type_corruption_rejects_the_complete_source(
    ) -> Result<(), Box<dyn Error>> {
        let (bytes, source) = fixture()?;
        let text = std::str::from_utf8(&bytes)?;
        for changed in [
            text.replacen("\"session_epoch\":\"7\"", "\"session_epoch\":\"8\"", 1),
            text.replacen("\"utcTime\"", "\"unprovenType\"", 1),
            text.replacen(
                "\"kind\":\"utcTime\"",
                "\"kind\":\"utcTime\",\"kind\":\"boolean\"",
                1,
            ),
        ] {
            assert!(compile(changed.as_bytes(), &source, 8 * 1024 * 1024).is_err());
        }
        let mut other = source;
        let AssetSource::Mms { channel_id, .. } = &mut other else {
            return Err("source kind".into());
        };
        *channel_id = 2;
        assert!(compile(&bytes, &other, 8 * 1024 * 1024).is_err());
        Ok(())
    }
}
