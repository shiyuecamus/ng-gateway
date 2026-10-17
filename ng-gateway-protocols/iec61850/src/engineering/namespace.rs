//! Borrowed declaration namespaces retain value origin and never establish an IED's runtime edition.

use super::{
    work::Work, BasicType, DataNode, DeclaredValue, FunctionalConstraint, InstanceValue,
    LogicalDevice, LogicalNode, NodeKind, PathComponent, Server, ValueKind, ValueType,
};
use crate::error::ProtocolError;
use std::cmp::Ordering;

pub mod coverage;
pub mod observation;

/// Attribute lookup uses exact concrete paths or an unmodified compact template scope.
#[derive(Clone, Copy)]
enum Prefix<'a> {
    Template,
    Root(&'a str),
    Concrete(&'a [PathComponent]),
}

#[derive(Clone, Copy)]
struct ObjectContext<'a, 'model> {
    node: &'model DataNode,
    prefix: Prefix<'a>,
}

/// A complete concrete DO/SDO selection; array positions are independent of numbered DO names.
pub struct Selection<'input> {
    /// Exact effective MMS domain, independently of the declared LD instance.
    pub domain: &'input str,
    /// Exact logical-node instance name.
    pub logical_node: &'input str,
    /// Complete selected DO/SDO path, including every concrete array axis.
    pub object: &'input [PathComponent],
}

/// Declaration extraction owns cumulative work/depth; it neither allocates nor expands arrays.
#[derive(Clone, Copy)]
pub struct Limits {
    /// All selector, path, value and lookup comparisons share this allowance.
    pub max_work: usize,
    /// Maximum concrete DO/SDO path length, including array selectors.
    pub max_depth: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_work: 100_000,
            max_depth: 32,
        }
    }
}

/// The value is a declaration expectation, never evidence that MMS returned that value.
#[derive(Clone, Copy)]
pub enum Origin<'model> {
    /// Unmodified original template default.
    Template(&'model DataNode),
    /// Non-empty original concrete DAI values override the template values.
    Instance(&'model InstanceValue),
}

/// Unknown reads, absent declarations and ambiguous declarations remain distinct.
#[derive(Clone, Copy)]
pub enum Resolution<'model> {
    /// A complete SCL declaration has no attribute at this exact namespace path.
    Absent,
    /// MMS type evidence has not read a namespace value or established its declaration.
    Unobserved,
    /// A declared namespace attribute has no instance or template value.
    Unspecified,
    /// Namespace metadata cannot select an active group from configuration values.
    SettingGroupRequired,
    /// Exactly one ungrouped original value was declared.
    Unique(&'model DeclaredValue),
}

/// One namespace attribute borrows its complete value evidence and actual semantic owner.
#[derive(Clone, Copy)]
pub struct Attribute<'model> {
    /// Original LN proving declaration coverage; absent on MMS observation-only graphs.
    pub declaration: Option<&'model LogicalNode>,
    /// Original declaration node; absent/unobserved paths never manufacture a node.
    pub node: Option<&'model DataNode>,
    /// Original selected value source; an empty DAI does not erase template defaults.
    pub origin: Option<Origin<'model>>,
    /// Independently effective declared valKind; this is not runtime write permission.
    pub value_kind: Option<ValueKind>,
    /// Exact original values, including unresolved group identities and duplicates.
    pub values: &'model [DeclaredValue],
    /// Resolution computed under the query's complete work/cancellation envelope.
    pub resolution: Resolution<'model>,
}

/// Four independent namespace owners; CDC namespace never inherits a data namespace by fiat.
#[derive(Clone, Copy)]
pub struct Declarations<'model> {
    /// Complete work consumed by extraction, available to a joined outer coordinator.
    pub work_used: usize,
    /// Original selected DO/SDO path depth, retained independently of hierarchy rule selection.
    pub object_depth: usize,
    /// Actual selected logical device.
    pub device: &'model LogicalDevice,
    /// Actual selected logical-node instance.
    pub logical_node: &'model LogicalNode,
    /// Actual selected DO/SDO instance declaration.
    pub object: &'model DataNode,
    /// LLN0.NamPlt.ldNs base namespace declaration.
    pub ld: Attribute<'model>,
    /// Selected LN's NamPlt.lnNs declaration.
    pub ln: Attribute<'model>,
    /// Selected DO/SDO's dataNs declaration.
    pub data: Attribute<'model>,
    /// Selected DO/SDO's cdcNs declaration, distinct from dataNs.
    pub cdc: Attribute<'model>,
}

impl Server {
    /// Extract exact declaration namespaces with complete concrete selection and final cancellation.
    /// A later qualifier separately proves inheritance, NSD pins, edition/profile and actual MMS values.
    pub fn namespace_declarations(
        &self,
        selection: Selection<'_>,
        limits: Limits,
        checkpoint: &mut dyn FnMut() -> Result<(), ProtocolError>,
    ) -> Result<Declarations<'_>, ProtocolError> {
        if limits.max_depth == 0 || limits.max_depth > 64 || selection.object.is_empty() {
            return Err(ProtocolError::InvalidConfiguration(
                "namespace selection depth",
            ));
        }
        let mut work = Work::new(limits.max_work, checkpoint)?;
        work.visit(
            selection
                .domain
                .len()
                .saturating_add(selection.logical_node.len()),
        )?;
        work.visit(
            selection.domain.len().saturating_mul(
                (usize::BITS - self.logical_devices.len().leading_zeros()) as usize,
            ),
        )?;
        let device = self
            .device(selection.domain)
            .ok_or(ProtocolError::InvalidValue("namespace domain is absent"))?;
        work.visit(
            selection.logical_node.len().saturating_mul(
                (usize::BITS - device.logical_nodes.len().leading_zeros()) as usize,
            ),
        )?;
        let logical_node = device
            .node(selection.logical_node)
            .ok_or(ProtocolError::InvalidValue("namespace LN is absent"))?;
        let mut object = None;
        let mut depth = 0usize;
        for component in selection.object {
            work.visit(
                1usize
                    .saturating_add(component.name.len())
                    .saturating_add(component.indices.len()),
            )?;
            depth = depth.saturating_add(1 + component.indices.len());
            if depth > limits.max_depth {
                return Err(ProtocolError::LimitExceeded {
                    resource: "namespace path depth",
                    limit: limits.max_depth,
                });
            }
            let node = match object {
                None => {
                    work.visit(component.name.len().saturating_mul(
                        (usize::BITS - logical_node.objects.len().leading_zeros()) as usize,
                    ))?;
                    logical_node.object(&component.name)
                }
                Some(parent) => {
                    let parent: &DataNode = parent;
                    work.visit(component.name.len().saturating_mul(
                        (usize::BITS - parent.children.len().leading_zeros()) as usize,
                    ))?;
                    parent.child(&component.name)
                }
            }
            .ok_or(ProtocolError::InvalidValue("namespace object is absent"))?;
            if !matches!(node.kind, NodeKind::DataObject { .. }) {
                return Err(ProtocolError::InvalidValue(
                    "namespace path must select only DO/SDO instances",
                ));
            }
            if component.indices.len() != node.array_dimensions.len()
                || component
                    .indices
                    .iter()
                    .zip(&node.array_dimensions)
                    .any(|(index, axis)| axis.count.is_none_or(|count| *index >= count))
            {
                return Err(ProtocolError::InvalidValue(
                    "namespace object array selection is unresolved or incomplete",
                ));
            }
            object = Some(node);
        }
        let object = object.ok_or(ProtocolError::InvalidValue("namespace object is absent"))?;
        let mut result = Declarations::compile(
            device,
            logical_node,
            object,
            Prefix::Concrete(selection.object),
            selection.object.len(),
            &mut work,
        )?;
        work.finish()?;
        result.work_used = work.consumed();
        Ok(result)
    }
}

impl<'model> Attribute<'model> {
    /// Read one exact original metadata field, preserving template/instance values separately.
    fn compile(
        logical_node: &'model LogicalNode,
        object: Option<ObjectContext<'_, 'model>>,
        plate: &str,
        name: &str,
        work: &mut Work<'_>,
    ) -> Result<Attribute<'model>, ProtocolError> {
        let declared = logical_node.declared_class.is_some();
        let parent = match object {
            Some(context) => Some(context.node),
            None => {
                work.visit(plate.len().saturating_mul(
                    (usize::BITS - logical_node.objects.len().leading_zeros()) as usize,
                ))?;
                logical_node.object(plate)
            }
        };
        if declared && object.is_none() && parent.is_some_and(|parent| {
            !parent.array_dimensions.is_empty()
                || !matches!(&parent.kind, NodeKind::DataObject { cdc: Some(cdc), .. } if cdc.as_ref() == "LPL")
        }) {
            return Err(ProtocolError::InvalidValue("namespace nameplate requires a scalar declared LPL owner"));
        }
        let node = match parent {
            Some(parent) => {
                work.visit(name.len().saturating_mul(
                    (usize::BITS - parent.children.len().leading_zeros()) as usize,
                ))?;
                parent.child(name)
            }
            None => None,
        };
        let Some(node) = node else {
            return Ok(Attribute {
                declaration: declared.then_some(logical_node),
                node: None,
                origin: None,
                value_kind: None,
                values: &[],
                resolution: if declared {
                    Resolution::Absent
                } else {
                    Resolution::Unobserved
                },
            });
        };
        if !declared {
            return Ok(Attribute {
                declaration: None,
                node: Some(node),
                origin: None,
                value_kind: None,
                values: &[],
                resolution: Resolution::Unobserved,
            });
        }
        if !matches!(
            node.kind,
            NodeKind::Value(ValueType::Declared(BasicType::VisibleString(255)))
        ) || !node.array_dimensions.is_empty()
        {
            return Err(ProtocolError::InvalidValue(
                "namespace attribute is not a scalar declared VisibleString255 metadata field",
            ));
        }
        // IEC 61850-7-1:2011 Tables 16-17 assign EX to all four namespace attributes.
        if node.functional_constraint != Some(FunctionalConstraint::Ex) {
            return Err(ProtocolError::InvalidValue(
                "namespace attribute requires Functional Constraint EX",
            ));
        }
        let prefix = object.map_or(Prefix::Root(plate), |context| context.prefix);
        let instance = match prefix {
            Prefix::Template => None,
            _ => {
                let prefix_len = match prefix {
                    Prefix::Root(_) => 1,
                    Prefix::Concrete(path) => path.len(),
                    Prefix::Template => 0,
                };
                let mut low = 0;
                let mut high = logical_node.instance_value_indices.len();
                let mut found = None;
                while low < high {
                    work.visit(1)?;
                    let middle = low + (high - low) / 2;
                    let candidate =
                        &logical_node.instance_values[logical_node.instance_value_indices[middle]];
                    let mut order = Ordering::Equal;
                    for (index, component) in candidate.path.iter().take(prefix_len + 1).enumerate()
                    {
                        let (expected_name, expected_indices) = if index == prefix_len {
                            (name, &[][..])
                        } else {
                            match prefix {
                                Prefix::Root(root) => (root, &[][..]),
                                Prefix::Concrete(path) => {
                                    (path[index].name.as_ref(), path[index].indices.as_slice())
                                }
                                Prefix::Template => {
                                    return Err(ProtocolError::InvalidValue(
                                        "template namespace has a concrete lookup",
                                    ))
                                }
                            }
                        };
                        work.visit(
                            1usize
                                .saturating_add(component.name.len())
                                .saturating_add(expected_name.len())
                                .saturating_add(component.indices.len())
                                .saturating_add(expected_indices.len()),
                        )?;
                        order = component
                            .name
                            .as_ref()
                            .cmp(expected_name)
                            .then_with(|| component.indices.as_slice().cmp(expected_indices));
                        if order != Ordering::Equal {
                            break;
                        }
                    }
                    if order == Ordering::Equal {
                        order = candidate.path.len().cmp(&(prefix_len + 1));
                    }
                    match order {
                        Ordering::Less => low = middle + 1,
                        Ordering::Greater => high = middle,
                        Ordering::Equal => {
                            found = Some(candidate);
                            break;
                        }
                    }
                }
                found
            }
        };
        let (origin, values) = match instance.filter(|instance| !instance.values.is_empty()) {
            Some(instance) => (Origin::Instance(instance), instance.values.as_slice()),
            None => (Origin::Template(node), node.default_values.as_slice()),
        };
        let mut grouped = false;
        for value in values {
            work.visit(1 + value.lexical.len())?;
            grouped |= value.setting_group.is_some();
        }
        let resolution = if grouped {
            Resolution::SettingGroupRequired
        } else {
            match values {
                [] => Resolution::Unspecified,
                [value] => Resolution::Unique(value),
                _ => {
                    return Err(ProtocolError::InvalidValue(
                        "namespace has competing ungrouped declaration values",
                    ))
                }
            }
        };
        Ok(Attribute {
            declaration: Some(logical_node),
            node: Some(node),
            origin: Some(origin),
            value_kind: instance
                .and_then(|value| value.value_kind)
                .or(node.value_kind),
            values,
            resolution,
        })
    }
}

impl<'model> Declarations<'model> {
    /// All namespace owners use one extraction work budget and one exact value lookup.
    fn compile(
        device: &'model LogicalDevice,
        logical_node: &'model LogicalNode,
        object: &'model DataNode,
        prefix: Prefix<'_>,
        object_depth: usize,
        work: &mut Work<'_>,
    ) -> Result<Self, ProtocolError> {
        work.visit(
            5usize.saturating_mul(
                (usize::BITS - device.logical_nodes.len().leading_zeros()) as usize,
            ),
        )?;
        let ld = match device.node("LLN0") {
            Some(ln0) => Attribute::compile(ln0, None, "NamPlt", "ldNs", work)?,
            None => Attribute {
                declaration: None,
                node: None,
                origin: None,
                value_kind: None,
                values: &[],
                resolution: Resolution::Unobserved,
            },
        };
        let ln = Attribute::compile(logical_node, None, "NamPlt", "lnNs", work)?;
        let context = Some(ObjectContext {
            node: object,
            prefix,
        });
        let data = Attribute::compile(logical_node, context, "", "dataNs", work)?;
        let cdc = Attribute::compile(logical_node, context, "", "cdcNs", work)?;
        Ok(Self {
            work_used: work.consumed(),
            object_depth,
            device,
            logical_node,
            object,
            ld,
            ln,
            data,
            cdc,
        })
    }
}
