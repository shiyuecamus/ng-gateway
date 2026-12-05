//! Topology and instance compilation, without runtime activation side effects.

use super::{
    bindings,
    error::{add, check, Error, SclNode},
    templates::Templates,
    Limits, Profile,
};
use crate::{
    engineering::{
        AccessPoint, DataNode, DeclaredValue, InstanceValue, LogicalDevice, LogicalNode, Model,
        NodeKind, PathComponent, Server, ValueKind,
    },
    scl::templates as scl_templates,
    xml::{Document, Node},
};
use std::{
    cmp::Ordering,
    collections::{BTreeMap, BTreeSet},
    mem::size_of,
};

pub(super) struct Budget {
    limits: Limits,
    nodes: usize,
    bytes: usize,
    expanded: usize,
    reference_work: usize,
}

impl Budget {
    fn new(limits: Limits) -> Self {
        Self {
            limits,
            nodes: 0,
            bytes: 0,
            expanded: 0,
            reference_work: 0,
        }
    }

    pub fn node<T>(&mut self) -> Result<(), Error> {
        add(
            &mut self.nodes,
            1,
            self.limits.max_model_nodes,
            "model nodes",
        )?;
        add(
            &mut self.bytes,
            size_of::<T>(),
            self.limits.max_model_bytes,
            "model bytes",
        )
    }

    pub fn expanded(&mut self, count: usize) -> Result<(), Error> {
        add(
            &mut self.expanded,
            count,
            self.limits.max_expanded_elements,
            "expanded elements",
        )
    }

    /// Charge known instance multiplicity without inventing an unknown array extent.
    pub fn expansion(
        &mut self,
        parent: Option<usize>,
        count: Option<u32>,
    ) -> Result<Option<usize>, Error> {
        if let Some(count) = count {
            check(
                count as usize,
                self.limits.max_expanded_elements,
                "expanded elements",
            )?;
        }
        let multiplicity = match (parent, count) {
            (_, Some(0)) => Some(0),
            (Some(parent), Some(count)) => Some(parent.checked_mul(count as usize).ok_or(
                Error::LimitExceeded {
                    resource: "expanded elements",
                    limit: self.limits.max_expanded_elements,
                },
            )?),
            _ => None,
        };
        self.expanded(multiplicity.unwrap_or(1))?;
        Ok(multiplicity)
    }

    pub fn text(&mut self, text: &str) -> Result<Box<str>, Error> {
        add(
            &mut self.bytes,
            text.len(),
            self.limits.max_model_bytes,
            "model bytes",
        )?;
        let mut owned = String::new();
        owned
            .try_reserve_exact(text.len())
            .map_err(|_| Error::AllocationFailed)?;
        owned.push_str(text);
        Ok(owned.into_boxed_str())
    }

    pub fn join(&mut self, parts: &[&str]) -> Result<Box<str>, Error> {
        let len = parts
            .iter()
            .try_fold(0_usize, |used, part| used.checked_add(part.len()))
            .ok_or(Error::LimitExceeded {
                resource: "model bytes",
                limit: self.limits.max_model_bytes,
            })?;
        add(
            &mut self.bytes,
            len,
            self.limits.max_model_bytes,
            "model bytes",
        )?;
        let mut value = String::new();
        value
            .try_reserve_exact(len)
            .map_err(|_| Error::AllocationFailed)?;
        for part in parts {
            value.push_str(part);
        }
        Ok(value.into_boxed_str())
    }

    pub fn search(&mut self, comparisons: usize) -> Result<(), Error> {
        add(
            &mut self.reference_work,
            comparisons,
            self.limits.max_reference_work,
            "reference work",
        )
    }

    pub fn lookup(&mut self, len: usize) -> Result<(), Error> {
        self.search((usize::BITS - len.leading_zeros()) as usize + 1)
    }

    pub fn index<T>(
        &mut self,
        values: &[T],
        compare: impl Fn(&T, &T) -> Ordering,
    ) -> Result<Box<[usize]>, Error> {
        let bytes = values
            .len()
            .checked_mul(size_of::<usize>())
            .ok_or(Error::LimitExceeded {
                resource: "model bytes",
                limit: self.limits.max_model_bytes,
            })?;
        add(
            &mut self.bytes,
            bytes,
            self.limits.max_model_bytes,
            "model bytes",
        )?;
        let mut indices = Vec::new();
        indices
            .try_reserve_exact(values.len())
            .map_err(|_| Error::AllocationFailed)?;
        indices.extend(0..values.len());
        indices.sort_unstable_by(|left, right| compare(&values[*left], &values[*right]));
        Ok(indices.into_boxed_slice())
    }
}

pub(super) fn push<T>(target: &mut Vec<T>, value: T) -> Result<(), Error> {
    target.try_reserve(1).map_err(|_| Error::AllocationFailed)?;
    target.push(value);
    Ok(())
}

pub(super) struct Compiler<'d, 'a> {
    xml: &'d Document<'a>,
    profile: Profile,
    limits: Limits,
}

#[derive(Clone, Copy)]
enum InstanceOwner<'s> {
    LogicalNode(&'s LogicalNode),
    Data(&'s DataNode),
}

impl<'s> InstanceOwner<'s> {
    fn size(self) -> usize {
        match self {
            Self::LogicalNode(node) => node.objects.len(),
            Self::Data(node) => node.children.len(),
        }
    }

    fn find(self, name: &str) -> Option<&'s DataNode> {
        match self {
            Self::LogicalNode(node) => node.object(name),
            Self::Data(node) => node.child(name),
        }
    }
}

impl<'d, 'a> Compiler<'d, 'a> {
    pub fn new(xml: &'d Document<'a>, profile: Profile, limits: Limits) -> Self {
        Self {
            xml,
            profile,
            limits,
        }
    }

    pub fn compile(&self) -> Result<Model, Error> {
        let header = self
            .xml
            .one(self.xml.root(), "Header")?
            .ok_or(Error::Missing {
                offset: self.xml.root().offset,
                field: "Header",
            })?;
        header.required("id")?;
        if self.profile == Profile::Edition2_2 {
            let uuid = header.required("uuid")?;
            if uuid.len() != 36
                || !uuid.bytes().enumerate().all(|(index, byte)| {
                    if matches!(index, 8 | 13 | 18 | 23) {
                        byte == b'-'
                    } else {
                        byte.is_ascii_hexdigit()
                    }
                })
            {
                return Err(header.invalid("Header uuid must be a hyphenated 128-bit UUID"));
            }
        }
        let mut budget = Budget::new(self.limits);
        budget.bytes = self.xml.charged_bytes();
        check(
            budget.bytes,
            self.limits.max_model_bytes,
            "combined XML/model bytes",
        )?;
        let templates = Templates::parse(self.xml, self.limits, &mut budget)?;
        let mut model = Model {
            servers: Vec::new(),
        };
        let mut endpoint_owners = BTreeMap::new();
        let mut ieds = BTreeSet::new();
        for ied in self.xml.named(self.xml.root(), "IED") {
            let name = identifier(ied, "name")?;
            unique(&mut ieds, name, ied, "IED")?;
            let access_points = named_nodes(self.xml, ied, "AccessPoint")?;
            let mut owners = BTreeMap::new();
            for (ap_name, access_point) in &access_points {
                let local = self.xml.one(access_point, "Server")?;
                let remote = self.xml.one(access_point, "ServerAt")?;
                if local.is_some() && remote.is_some() {
                    return Err(access_point.invalid("Server and ServerAt are mutually exclusive"));
                }
                if let Some(server) = local {
                    budget.node::<Server>()?;
                    let mut compiled = Server {
                        ied_name: Some(budget.text(name)?),
                        access_points: Vec::new(),
                        logical_devices: Vec::new(),
                        device_indices: Box::default(),
                    };
                    let mut instances = BTreeSet::new();
                    let mut domains = BTreeSet::new();
                    for device in self.xml.named(server, "LDevice") {
                        let instance = identifier(device, "inst")?;
                        unique(&mut instances, instance, device, "LD instance")?;
                        let compiled_device = self.device(name, device, &templates, &mut budget)?;
                        if !domains.insert(compiled_device.domain.clone()) {
                            return Err(Error::Duplicate {
                                offset: device.offset,
                                kind: "logical-device domain",
                                name: compiled_device.domain,
                            });
                        }
                        push(&mut compiled.logical_devices, compiled_device)?;
                    }
                    let server_id = model.servers.len();
                    compiled.device_indices = budget
                        .index(&compiled.logical_devices, |left, right| {
                            left.domain.cmp(&right.domain)
                        })?;
                    bindings::compile(self.xml, server, &mut compiled, self.profile, &mut budget)?;
                    push(&mut model.servers, compiled)?;
                    owners.insert(*ap_name, server_id);
                }
            }
            for (ap_name, access_point) in &access_points {
                if let Some(owner_name) = server_owner(
                    self.xml,
                    &access_points,
                    access_point,
                    self.limits.max_type_depth,
                )? {
                    let id = owners
                        .get(owner_name)
                        .copied()
                        .ok_or_else(|| unresolved(access_point, "server owner", owner_name))?;
                    budget.node::<AccessPoint>()?;
                    let point = AccessPoint {
                        name: budget.text(ap_name)?,
                        addresses: Vec::new(),
                    };
                    endpoint_owners.insert(
                        (name, *ap_name),
                        Some((id, model.servers[id].access_points.len())),
                    );
                    push(&mut model.servers[id].access_points, point)?;
                } else {
                    endpoint_owners.insert((name, *ap_name), None);
                }
            }
        }
        bindings::communication(self.xml, &mut model, &endpoint_owners, &mut budget)?;
        Ok(model)
    }

    fn device(
        &self,
        ied_name: &str,
        device: &'d Node<'a>,
        templates: &Templates<'d, 'a>,
        budget: &mut Budget,
    ) -> Result<LogicalDevice, Error> {
        budget.node::<LogicalDevice>()?;
        let instance = identifier(device, "inst")?;
        let domain = if let Some(domain) = device.attribute("ldName") {
            if self.profile == Profile::Edition1 {
                return Err(device.unsupported("ldName in Edition 1 SCL"));
            }
            valid_identifier(domain, device)?;
            budget.text(domain)?
        } else {
            budget.join(&[ied_name, instance])?
        };
        let mut result = LogicalDevice {
            declared_instance: Some(budget.text(instance)?),
            domain,
            logical_nodes: Vec::new(),
            node_indices: Box::default(),
            observed_directory: None,
        };
        let ln0 = self.xml.one(device, "LN0")?.ok_or(Error::Missing {
            offset: device.offset,
            field: "LN0",
        })?;
        push(
            &mut result.logical_nodes,
            self.logical_node(ln0, templates, budget)?,
        )?;
        let mut names = BTreeSet::new();
        names.insert(result.logical_nodes[0].name.clone());
        for node in self.xml.named(device, "LN") {
            let compiled = self.logical_node(node, templates, budget)?;
            if !names.insert(compiled.name.clone()) {
                return Err(Error::Duplicate {
                    offset: node.offset,
                    kind: "logical node",
                    name: compiled.name,
                });
            }
            push(&mut result.logical_nodes, compiled)?;
        }
        result.node_indices = budget.index(&result.logical_nodes, |left, right| {
            left.name.cmp(&right.name)
        })?;
        Ok(result)
    }

    fn logical_node(
        &self,
        node: &'d Node<'a>,
        templates: &Templates<'d, 'a>,
        budget: &mut Budget,
    ) -> Result<LogicalNode, Error> {
        budget.node::<LogicalNode>()?;
        let class = identifier(node, "lnClass")?;
        let prefix = node.attribute("prefix").unwrap_or("");
        let instance = node.attribute("inst").unwrap_or("");
        if node.name == Some("LN0")
            && (class != "LLN0" || !prefix.is_empty() || !instance.is_empty())
        {
            return Err(node.invalid("LN0 must have LLN0 class and empty prefix/instance"));
        }
        if !prefix.is_empty() {
            valid_identifier(prefix, node)?;
        }
        if !instance
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
        {
            return Err(node.invalid("invalid logical-node instance"));
        }
        let objects = templates.instantiate(node, class, budget)?;
        let object_indices = budget.index(&objects, |left, right| left.name.cmp(&right.name))?;
        let mut result = LogicalNode {
            name: budget.join(&[prefix, class, instance])?,
            declared_class: Some(budget.text(class)?),
            objects,
            object_indices,
            instance_values: Vec::new(),
            instance_value_indices: Box::default(),
            data_sets: Vec::new(),
            reports: Vec::new(),
            goose: Vec::new(),
        };
        let mut paths = BTreeSet::new();
        let mut instance_values = Vec::new();
        for instance in self.xml.named(node, "DOI") {
            self.instance(
                instance,
                InstanceOwner::LogicalNode(&result),
                &mut Vec::new(),
                &mut paths,
                &mut instance_values,
                budget,
            )?;
        }
        let maximum_path_work = instance_values.iter().fold(0usize, |maximum, value| {
            maximum.max(value.path.iter().fold(1usize, |total, component| {
                total.saturating_add(1 + component.name.len() + component.indices.len())
            }))
        });
        budget.search(
            instance_values
                .len()
                .saturating_mul(2 + (usize::BITS - instance_values.len().leading_zeros()) as usize)
                .saturating_mul(maximum_path_work)
                .saturating_mul(2),
        )?;
        result.instance_value_indices =
            budget.index(&instance_values, |left, right| left.path.cmp(&right.path))?;
        result.instance_values = instance_values;
        Ok(result)
    }

    fn instance(
        &self,
        instance: &'d Node<'a>,
        owner: InstanceOwner<'_>,
        path: &mut Vec<PathComponent>,
        seen: &mut BTreeSet<(&'d str, Option<u32>)>,
        values: &mut Vec<InstanceValue>,
        budget: &mut Budget,
    ) -> Result<(), Error> {
        check(path.len() + 1, self.limits.max_type_depth, "instance depth")?;
        let name = identifier(instance, "name")?;
        budget.lookup(owner.size())?;
        let declaration = owner
            .find(name)
            .ok_or_else(|| unresolved(instance, "instance declaration", name))?;
        let index = optional_u32(instance, "ix")?;
        match (declaration.array_dimensions.as_ref(), index) {
            ([], Some(_)) => return Err(instance.invalid("array index on a scalar instance")),
            ([axis], Some(index)) if axis.count.is_some_and(|count| index >= count) => {
                return Err(instance.invalid("instance array index is out of range"))
            }
            ([_], None)
                if self
                    .xml
                    .children(instance)
                    .any(|child| matches!(child.name, Some("SDI" | "DAI" | "Val"))) =>
            {
                return Err(instance.unsupported("array instance values without an explicit index"));
            }
            _ => {}
        }
        match (instance.name, &declaration.kind) {
            (Some("DOI"), NodeKind::DataObject { .. }) => {}
            (Some("SDI"), NodeKind::DataObject { .. } | NodeKind::Structure) => {}
            (Some("DAI"), NodeKind::Value(_) | NodeKind::Enumeration { .. }) => {}
            _ => {
                return Err(
                    instance.invalid("instance kind does not match its template declaration")
                )
            }
        }
        budget.node::<PathComponent>()?;
        if index.is_some() {
            budget.node::<u32>()?;
        }
        push(
            path,
            PathComponent {
                name: budget.text(name)?,
                indices: index.into_iter().collect(),
            },
        )?;
        if !seen.insert((name, index)) {
            return Err(Error::Duplicate {
                offset: instance.offset,
                kind: "instance path",
                name: budget.text(name)?,
            });
        }
        if instance.name == Some("DAI") {
            budget.node::<InstanceValue>()?;
            let mut copy = Vec::new();
            for component in path.iter() {
                budget.node::<PathComponent>()?;
                for _ in &component.indices {
                    budget.node::<u32>()?;
                }
                push(
                    &mut copy,
                    PathComponent {
                        name: budget.text(&component.name)?,
                        indices: component.indices.clone(),
                    },
                )?;
            }
            let declared = declared_values(self.xml, instance, budget)?;
            scl_templates::validate_values(declaration, &declared, instance)?;
            push(
                values,
                InstanceValue {
                    path: copy,
                    values: declared,
                    value_kind: instance
                        .attribute("valKind")
                        .map(|value| value_kind(value, instance))
                        .transpose()?,
                    short_address: instance
                        .attribute("sAddr")
                        .map(|value| budget.text(value))
                        .transpose()?,
                },
            )?;
        } else {
            let mut children = BTreeSet::new();
            for child in self.xml.children(instance) {
                match child.name {
                    Some("SDI" | "DAI") => self.instance(
                        child,
                        InstanceOwner::Data(declaration),
                        path,
                        &mut children,
                        values,
                        budget,
                    )?,
                    Some("Text" | "Private") | None => {}
                    _ => return Err(child.invalid("unexpected data-instance child")),
                }
            }
        }
        path.pop();
        Ok(())
    }
}

fn server_owner<'d, 'a>(
    xml: &'d Document<'a>,
    points: &BTreeMap<&'d str, &'d Node<'a>>,
    point: &'d Node<'a>,
    max_depth: usize,
) -> Result<Option<&'d str>, Error> {
    let mut visited = BTreeSet::new();
    let mut current = point;
    loop {
        let name = identifier(current, "name")?;
        if !visited.insert(name) {
            return Err(Error::Cycle {
                offset: current.offset,
                kind: "ServerAt",
            });
        }
        check(visited.len(), max_depth, "ServerAt depth")?;
        if xml.one(current, "Server")?.is_some() {
            return Ok(Some(name));
        }
        let Some(reference) = xml.one(current, "ServerAt")? else {
            return Ok(None);
        };
        let owner = identifier(reference, "apName")?;
        current = points
            .get(owner)
            .copied()
            .ok_or_else(|| unresolved(reference, "access point", owner))?;
        if xml.one(current, "Server")?.is_none() && xml.one(current, "ServerAt")?.is_none() {
            return Err(reference.invalid("ServerAt target has no server"));
        }
    }
}

pub(super) fn named_nodes<'d, 'a>(
    xml: &'d Document<'a>,
    parent: &Node<'a>,
    name: &'static str,
) -> Result<BTreeMap<&'d str, &'d Node<'a>>, Error> {
    let mut result = BTreeMap::new();
    for node in xml.named(parent, name) {
        let id = identifier(node, "name")?;
        if result.insert(id, node).is_some() {
            return Err(Error::Duplicate {
                offset: node.offset,
                kind: name,
                name: id.into(),
            });
        }
    }
    Ok(result)
}

pub(super) fn unique<'a>(
    set: &mut BTreeSet<&'a str>,
    name: &'a str,
    node: &Node<'_>,
    kind: &'static str,
) -> Result<(), Error> {
    if set.insert(name) {
        Ok(())
    } else {
        Err(Error::Duplicate {
            offset: node.offset,
            kind,
            name: name.into(),
        })
    }
}

pub(super) fn unresolved(node: &Node<'_>, kind: &'static str, name: &str) -> Error {
    Error::Unresolved {
        offset: node.offset,
        kind,
        name: name.into(),
    }
}

pub(super) fn valid_identifier(value: &str, node: &Node<'_>) -> Result<(), Error> {
    if value.is_empty()
        || !value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
    {
        return Err(node.invalid("identifier must contain ASCII letters, digits or underscores"));
    }
    Ok(())
}

pub(super) fn identifier<'n>(node: &'n Node<'_>, name: &'static str) -> Result<&'n str, Error> {
    let value = node.required(name)?;
    valid_identifier(value, node)?;
    Ok(value)
}

pub(super) fn optional_u32(node: &Node<'_>, name: &'static str) -> Result<Option<u32>, Error> {
    node.attribute(name)
        .map(|value| {
            value
                .trim()
                .parse()
                .map_err(|_| node.invalid("expected an unsigned 32-bit decimal integer"))
        })
        .transpose()
}

pub(super) fn boolean(
    node: Option<&Node<'_>>,
    name: &'static str,
    default: bool,
) -> Result<bool, Error> {
    let Some(node) = node else {
        return Ok(default);
    };
    match node.attribute(name).map(str::trim) {
        None => Ok(default),
        Some("true" | "1") => Ok(true),
        Some("false" | "0") => Ok(false),
        _ => Err(node.invalid("expected XML boolean true/false/1/0")),
    }
}

pub(super) fn value_kind(value: &str, node: &Node<'_>) -> Result<ValueKind, Error> {
    match value {
        "Spec" => Ok(ValueKind::Specification),
        "Conf" => Ok(ValueKind::Configuration),
        "RO" => Ok(ValueKind::ReadOnly),
        "Set" => Ok(ValueKind::Set),
        _ => Err(node.invalid("unknown valKind")),
    }
}

pub(super) fn declared_values(
    xml: &Document<'_>,
    node: &Node<'_>,
    budget: &mut Budget,
) -> Result<Vec<DeclaredValue>, Error> {
    let mut result = Vec::new();
    let mut groups = BTreeSet::new();
    for value in xml.named(node, "Val") {
        let group = optional_u32(value, "sGroup")?;
        if group == Some(0) {
            return Err(value.invalid("setting-group number must be positive"));
        }
        if !groups.insert(group) {
            return Err(value.invalid("duplicate Val setting-group identity"));
        }
        budget.node::<DeclaredValue>()?;
        push(
            &mut result,
            DeclaredValue {
                setting_group: group,
                lexical: budget.text(value.text())?,
            },
        )?;
    }
    Ok(result)
}
