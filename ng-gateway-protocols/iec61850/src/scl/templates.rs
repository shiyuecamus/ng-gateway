//! Template reference validation and bounded, compact instantiation.

use super::{
    cardinality::{Count, Scope},
    compile::{
        boolean, declared_values, identifier, optional_u32, push, unresolved, value_kind, Budget,
    },
    error::{check, Error, SclNode},
    Limits, Profile,
};
use crate::{
    engineering::{
        BasicType, ChangeTriggers, DataNode, DeclaredValue, EnumValue, FunctionalConstraint,
        NodeKind, ValueKind, ValueType,
    },
    xml::{Document, Node},
};
use std::{
    collections::{BTreeMap, BTreeSet},
    str::FromStr,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Kind {
    LogicalNode,
    DataObject,
    Attribute,
    Enumeration,
}

type Key<'a> = (Kind, &'a str);

#[derive(Clone, Copy)]
struct Metrics {
    depth: usize,
}

/// Indexed members of one exact template; count references never search globally.
struct Template<'d, 'a> {
    /// Complete immutable declaration, borrowed from the validated XML arena.
    node: &'d Node<'a>,
    /// Same-definition names only; no cross-template count lookup exists.
    fields: BTreeMap<&'d str, &'d Node<'a>>,
}

/// Inherited field semantics and concrete cardinality ownership for one scope.
struct FieldContext<'d, 'a> {
    /// A structured DA's FC is inherited by its BDA descendants.
    functional_constraint: Option<FunctionalConstraint>,
    /// Trigger declarations remain separate from runtime changes.
    triggers: ChangeTriggers,
    /// Concrete instance containers represented by this compact field type.
    scope: Scope<'d, 'a>,
    /// Known ancestor element multiplicity; None prevents a fabricated expansion bound.
    multiplicity: Option<usize>,
}

pub(super) struct Templates<'d, 'a> {
    xml: &'d Document<'a>,
    entries: BTreeMap<Key<'d>, Template<'d, 'a>>,
    metrics: BTreeMap<Key<'d>, Metrics>,
    enum_labels: BTreeMap<&'d str, BTreeSet<&'d str>>,
    limits: Limits,
    profile: Profile,
}

impl<'d, 'a> Templates<'d, 'a> {
    pub fn parse(
        xml: &'d Document<'a>,
        limits: Limits,
        budget: &mut Budget,
    ) -> Result<Self, Error> {
        let mut result = Self {
            xml,
            entries: BTreeMap::new(),
            metrics: BTreeMap::new(),
            enum_labels: BTreeMap::new(),
            limits,
            profile: Profile::try_from(xml.root())?,
        };
        if let Some(root) = xml.one(xml.root(), "DataTypeTemplates")? {
            let mut identifiers = BTreeSet::new();
            for node in xml.children(root) {
                let kind = match node.name {
                    Some("LNodeType") => Kind::LogicalNode,
                    Some("DOType") => Kind::DataObject,
                    Some("DAType") => Kind::Attribute,
                    Some("EnumType") => Kind::Enumeration,
                    None => continue,
                    _ => return Err(node.invalid("unexpected DataTypeTemplates child")),
                };
                let id = node.required("id")?;
                let mut fields = BTreeMap::new();
                for field in xml.children(node) {
                    if matches!(field.name, Some("DO" | "SDO" | "DA" | "BDA")) {
                        budget.node::<(&str, &Node<'_>)>()?;
                        let name = identifier(field, "name")?;
                        if fields.insert(name, field).is_some() {
                            return Err(field.invalid("duplicate template field name"));
                        }
                    }
                }
                budget.node::<Template<'d, 'a>>()?;
                if result
                    .entries
                    .insert((kind, id), Template { node, fields })
                    .is_some()
                {
                    return Err(Error::Duplicate {
                        offset: node.offset,
                        kind: "type template",
                        name: id.into(),
                    });
                }
                // The global uniqueDTT_ID constraint was added by B4. Earlier
                // schemas scope the key by kind and are not silently tightened.
                if xml.root().attribute("release").is_some() && !identifiers.insert(id) {
                    return Err(Error::Duplicate {
                        offset: node.offset,
                        kind: "global template ID",
                        name: id.into(),
                    });
                }
                if kind == Kind::Enumeration {
                    result
                        .enum_labels
                        .insert(id, xml.named(node, "EnumVal").map(Node::text).collect());
                }
            }
        }
        let mut metrics = BTreeMap::new();
        for key in result.entries.keys().copied() {
            result.visit(key, &mut BTreeSet::new(), &mut metrics, budget)?;
        }
        result.metrics = metrics;
        Ok(result)
    }

    fn get(&self, key: Key<'d>, at: &Node<'_>) -> Result<&Template<'d, 'a>, Error> {
        self.entries.get(&key).ok_or_else(|| {
            unresolved(
                at,
                match key.0 {
                    Kind::LogicalNode => "LNodeType",
                    Kind::DataObject => "DOType",
                    Kind::Attribute => "DAType",
                    Kind::Enumeration => "EnumType",
                },
                key.1,
            )
        })
    }

    fn visit(
        &self,
        key: Key<'d>,
        active: &mut BTreeSet<Key<'d>>,
        complete: &mut BTreeMap<Key<'d>, Metrics>,
        budget: &mut Budget,
    ) -> Result<Metrics, Error> {
        if let Some(metrics) = complete.get(&key) {
            return Ok(*metrics);
        }
        budget.lookup(self.entries.len())?;
        let definition = self.get(key, self.xml.root())?;
        let template = definition.node;
        if !active.insert(key) {
            return Err(Error::Cycle {
                offset: template.offset,
                kind: "type template",
            });
        }
        check(active.len(), self.limits.max_type_depth, "type depth")?;
        let mut names = BTreeSet::new();
        let mut ordinals = BTreeSet::new();
        let mut metrics = Metrics { depth: 1 };
        if key.0 == Kind::LogicalNode {
            identifier(template, "lnClass")?;
        }
        if key.0 == Kind::DataObject {
            template.required("cdc")?;
        }
        for field in self.xml.children(template) {
            if matches!(field.name, None | Some("Text" | "Private" | "ProtNs")) {
                continue;
            }
            if key.0 == Kind::Enumeration {
                if field.name != Some("EnumVal") {
                    return Err(field.invalid("unexpected EnumType child"));
                }
                let ordinal = enum_ordinal(field)?;
                if !ordinals.insert(ordinal) || !names.insert(field.text()) {
                    return Err(field.invalid("duplicate EnumVal ordinal or label"));
                }
                continue;
            }
            let expected = matches!(
                (key.0, field.name),
                (Kind::LogicalNode, Some("DO"))
                    | (Kind::DataObject, Some("SDO" | "DA"))
                    | (Kind::Attribute, Some("BDA"))
            );
            if !expected {
                return Err(field.invalid("template field kind does not match its owner"));
            }
            let name = identifier(field, "name")?;
            budget.search(1)?;
            if !names.insert(name) {
                return Err(Error::Duplicate {
                    offset: field.offset,
                    kind: "template field",
                    name: name.into(),
                });
            }
            let reference = match field.name {
                Some("DO" | "SDO") => Some((Kind::DataObject, field.required("type")?)),
                Some("DA" | "BDA") => {
                    let basic = field.required("bType")?;
                    if field.name == Some("DA") {
                        FunctionalConstraint::from_str(field.required("fc")?)
                            .map_err(|_| field.invalid("unknown Functional Constraint"))?;
                    }
                    value_kind(field.attribute("valKind").unwrap_or("Set"), field)?;
                    if field.name == Some("DA") {
                        boolean(Some(field), "dchg", false)?;
                        boolean(Some(field), "qchg", false)?;
                        boolean(Some(field), "dupd", false)?;
                    }
                    self.validate_defaults(field, basic)?;
                    match basic {
                        "Struct" => Some((Kind::Attribute, field.required("type")?)),
                        "Enum" => Some((Kind::Enumeration, field.required("type")?)),
                        _ => {
                            basic_type(basic, field)?;
                            None
                        }
                    }
                }
                _ => return Err(field.invalid("invalid template field")),
            };
            let child = reference
                .map(|key| self.visit(key, active, complete, budget))
                .transpose()?;
            if let Some(child) = child {
                metrics.depth = metrics.depth.max(child.depth + 1);
            }
            let count = Count::parse(field)?;
            if self.profile == Profile::Edition1
                && field.name == Some("SDO")
                && field.attribute("count").is_some()
            {
                return Err(field.unsupported("SDO count in Edition 1 SCL"));
            }
            if self.profile == Profile::Edition1 && matches!(count, Count::Reference(_)) {
                return Err(field.unsupported("symbolic array cardinality in Edition 1 SCL"));
            }
            count.counter(&definition.fields, field, self.xml, budget)?;
        }
        check(metrics.depth, self.limits.max_type_depth, "type depth")?;
        active.remove(&key);
        complete.insert(key, metrics);
        Ok(metrics)
    }

    fn validate_defaults(&self, field: &Node<'_>, basic: &str) -> Result<(), Error> {
        let mut groups = BTreeSet::new();
        for value in self.xml.named(field, "Val") {
            let group = optional_u32(value, "sGroup")?;
            if group == Some(0) || !groups.insert(group) {
                return Err(value.invalid("invalid or duplicate Val setting-group identity"));
            }
            let valid = match basic {
                "Struct" => false,
                "Enum" => self
                    .enum_labels
                    .get(field.required("type")?)
                    .ok_or_else(|| {
                        unresolved(field, "EnumType", field.attribute("type").unwrap_or(""))
                    })?
                    .contains(value.text()),
                _ => primitive_value(basic_type(basic, field)?, value.text()),
            };
            if !valid {
                return Err(value.invalid("Val does not match the declared data type"));
            }
        }
        Ok(())
    }

    pub fn instantiate(
        &self,
        node: &'d Node<'a>,
        class: &str,
        budget: &mut Budget,
    ) -> Result<Vec<DataNode>, Error> {
        let id = node.required("lnType")?;
        let template = self.get((Kind::LogicalNode, id), node)?;
        if template.node.required("lnClass")? != class {
            return Err(node.invalid("logical-node class disagrees with LNodeType"));
        }
        let metrics = self
            .metrics
            .get(&(Kind::LogicalNode, id))
            .ok_or_else(|| node.invalid("unvalidated LNodeType"))?;
        check(metrics.depth, self.limits.max_type_depth, "type depth")?;
        self.fields(
            template,
            FieldContext {
                functional_constraint: None,
                triggers: ChangeTriggers::default(),
                scope: Scope::root(self.xml, node, budget)?,
                multiplicity: Some(1),
            },
            budget,
        )
    }

    fn fields(
        &self,
        template: &Template<'d, 'a>,
        context: FieldContext<'d, 'a>,
        budget: &mut Budget,
    ) -> Result<Vec<DataNode>, Error> {
        let mut result = Vec::new();
        for field in self.xml.children(template.node) {
            if !matches!(field.name, Some("DO" | "SDO" | "DA" | "BDA")) {
                continue;
            }
            budget.node::<DataNode>()?;
            let name = identifier(field, "name")?;
            let count = Count::parse(field)?;
            let counter = count.counter(&template.fields, field, self.xml, budget)?;
            let dimension = count.resolve(field, counter, &context.scope, self.xml, budget)?;
            let multiplicity = budget.expansion(
                context.multiplicity,
                dimension.as_ref().map_or(Some(1), |axis| axis.count),
            )?;
            let array_dimensions = dimension.into_iter().collect::<Vec<_>>().into_boxed_slice();
            let mut data = DataNode {
                name: budget.text(name)?,
                kind: NodeKind::Structure,
                array_dimensions,
                structure_packed: None,
                projections: Vec::new(),
                observed_reads: Vec::new(),
                functional_constraint: context.functional_constraint,
                value_kind: Some(ValueKind::Set),
                change_triggers: Some(context.triggers),
                default_values: Vec::new(),
                children: Vec::new(),
                child_indices: Box::default(),
                constraint_mask: 0,
            };
            if matches!(field.name, Some("DO" | "SDO")) {
                let target = self.get((Kind::DataObject, field.required("type")?), field)?;
                data.kind = NodeKind::DataObject {
                    cdc: Some(budget.text(target.node.required("cdc")?)?),
                    transient: Some(boolean(Some(field), "transient", false)?),
                };
                data.children = self.fields(
                    target,
                    FieldContext {
                        functional_constraint: None,
                        triggers: ChangeTriggers::default(),
                        scope: context.scope.child(
                            self.xml,
                            name,
                            !data.array_dimensions.is_empty(),
                            multiplicity,
                            budget,
                        )?,
                        multiplicity,
                    },
                    budget,
                )?;
            } else {
                if field.name == Some("DA") {
                    data.functional_constraint = Some(
                        field
                            .required("fc")?
                            .parse()
                            .map_err(|_| field.invalid("unknown Functional Constraint"))?,
                    );
                    data.change_triggers = Some(ChangeTriggers {
                        data_change: boolean(Some(field), "dchg", false)?,
                        quality_change: boolean(Some(field), "qchg", false)?,
                        data_update: boolean(Some(field), "dupd", false)?,
                    });
                }
                data.value_kind = Some(value_kind(
                    field.attribute("valKind").unwrap_or("Set"),
                    field,
                )?);
                let kind = field.required("bType")?;
                match kind {
                    "Struct" => {
                        let target = self.get((Kind::Attribute, field.required("type")?), field)?;
                        data.children = self.fields(
                            target,
                            FieldContext {
                                functional_constraint: data.functional_constraint,
                                triggers: data.change_triggers.ok_or_else(|| {
                                    field.invalid("declared attribute triggers are absent")
                                })?,
                                scope: context.scope.child(
                                    self.xml,
                                    name,
                                    !data.array_dimensions.is_empty(),
                                    multiplicity,
                                    budget,
                                )?,
                                multiplicity,
                            },
                            budget,
                        )?;
                    }
                    "Enum" => {
                        let id = field.required("type")?;
                        let target = self.get((Kind::Enumeration, id), field)?;
                        let mut values = Vec::new();
                        for value in self.xml.named(target.node, "EnumVal") {
                            budget.node::<EnumValue>()?;
                            push(
                                &mut values,
                                EnumValue {
                                    ordinal: enum_ordinal(value)?,
                                    label: budget.text(value.text())?,
                                },
                            )?;
                        }
                        data.kind = NodeKind::Enumeration {
                            type_id: budget.text(id)?,
                            values,
                        };
                    }
                    _ => data.kind = NodeKind::Value(ValueType::Declared(basic_type(kind, field)?)),
                }
                data.default_values = declared_values(self.xml, field, budget)?;
                validate_values(&data, &data.default_values, field)?;
            }
            data.child_indices =
                budget.index(&data.children, |left, right| left.name.cmp(&right.name))?;
            data.constraint_mask = data.children.iter().fold(
                data.functional_constraint
                    .map_or(0, FunctionalConstraint::mask),
                |mask, child| mask | child.constraint_mask,
            );
            push(&mut result, data)?;
        }
        Ok(result)
    }
}

fn enum_ordinal(node: &Node<'_>) -> Result<i32, Error> {
    node.required("ord")?
        .trim()
        .parse()
        .map_err(|_| node.invalid("invalid EnumVal signed 32-bit ordinal"))
}

/// Adapt the canonical primitive conversion at the actual SCL source/error boundary.
fn basic_type(name: &str, node: &Node<'_>) -> Result<BasicType, Error> {
    name.parse()
        .map_err(|_| node.unsupported("basic data type"))
}

/// Validate values where the SCL primitive has an unambiguous lexical domain.
/// Protocol-specific bit/time/address text remains declared evidence, not decoded data.
pub(super) fn validate_values(
    declaration: &DataNode,
    values: &[DeclaredValue],
    at: &Node<'_>,
) -> Result<(), Error> {
    for value in values {
        let valid = match &declaration.kind {
            NodeKind::Value(ValueType::Declared(basic)) => primitive_value(*basic, &value.lexical),
            NodeKind::Enumeration { values, .. } => values
                .iter()
                .any(|declared| declared.label == value.lexical),
            NodeKind::Value(ValueType::Observed(_))
            | NodeKind::Structure
            | NodeKind::DataObject { .. } => false,
        };
        if !valid {
            return Err(at.invalid("Val does not match the declared data type"));
        }
    }
    Ok(())
}

fn primitive_value(basic: BasicType, lexical: &str) -> bool {
    let text = lexical.trim_matches([' ', '\t', '\n', '\r']);
    match basic {
        BasicType::Boolean => matches!(text, "true" | "false" | "1" | "0"),
        BasicType::Signed(bits) => text.parse::<i128>().is_ok_and(|value| {
            bits == 128 || (-(1_i128 << (bits - 1))..(1_i128 << (bits - 1))).contains(&value)
        }),
        BasicType::Unsigned(bits) => text
            .parse::<u128>()
            .is_ok_and(|value| value < (1_u128 << bits)),
        BasicType::Float(bits) => {
            matches!(text, "INF" | "-INF" | "NaN")
                || text.bytes().all(|byte| {
                    byte.is_ascii_digit() || matches!(byte, b'+' | b'-' | b'.' | b'e' | b'E')
                }) && if bits == 32 {
                    text.parse::<f32>().is_ok()
                } else {
                    text.parse::<f64>().is_ok()
                }
        }
        BasicType::VisibleString(max) => {
            lexical.len() <= usize::from(max)
                && lexical.bytes().all(|byte| (0x20..=0x7e).contains(&byte))
        }
        BasicType::UnicodeString(max) => lexical.chars().count() <= usize::from(max),
        _ => true,
    }
}
