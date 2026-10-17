//! Ordered data-set projection and declared report/GOOSE relationships.

use super::{
    compile::{
        boolean, identifier, optional_u32, push, unique, unresolved, valid_identifier, Budget,
    },
    error::{Error, SclNode},
    Profile,
};
use crate::xml::{Document, Node};
use crate::{
    engineering::{
        AddressParameter, DataNode, DataSet, DataSetMember, DeclaredReportClient,
        FunctionalConstraint, GooseAddress, GooseControl, GooseSecurity, LogicalNode, Model,
        NetworkAddress, NodeKind, PathComponent, ReportControl, ReportDataSet, ReportEvidence,
        ReportOptions, ReportTriggers, Server,
    },
    mms::{
        alternate::{AlternateAccess, Entry, Selection},
        codec::{ObjectName, VariableDefinition},
        report::rcb::Kind,
    },
};
use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet},
    net::IpAddr,
};

/// SCL-only reference index, discarded after adapting declarations to domain identity.
fn declaration_devices(
    server: &Server,
    raw: &Node<'_>,
    budget: &mut Budget,
) -> Result<Box<[usize]>, Error> {
    if server
        .logical_devices
        .iter()
        .any(|device| device.declared_instance.is_none())
    {
        return Err(raw.invalid("SCL logical device declaration identity is absent"));
    }
    budget.index(&server.logical_devices, |left, right| {
        left.declared_instance.cmp(&right.declared_instance)
    })
}

pub(super) fn compile(
    xml: &Document<'_>,
    raw: &Node<'_>,
    server: &mut Server,
    profile: Profile,
    budget: &mut Budget,
) -> Result<(), Error> {
    let declarations = declaration_devices(server, raw, budget)?;
    for (device_index, device) in xml.named(raw, "LDevice").enumerate() {
        let ln0 = xml.one(device, "LN0")?.ok_or(Error::Missing {
            offset: device.offset,
            field: "LN0",
        })?;
        for (node_index, node) in std::iter::once(ln0)
            .chain(xml.named(device, "LN"))
            .enumerate()
        {
            let mut sets = Vec::new();
            let mut names = BTreeSet::new();
            for data_set in xml.named(node, "DataSet") {
                let name = identifier(data_set, "name")?;
                unique(&mut names, name, data_set, "data set")?;
                budget.node::<DataSet>()?;
                let mut compiled = DataSet {
                    name: budget.text(name)?,
                    members: Vec::new(),
                    observed_deletable: None,
                };
                for member in xml.named(data_set, "FCDA") {
                    if profile == Profile::Edition1 && member.attribute("ix").is_some() {
                        return Err(member.unsupported("FCDA ix in Edition 1 SCL"));
                    }
                    let member = data_set_member(member, server, &declarations, budget)?;
                    push(&mut compiled.members, member)?;
                }
                if compiled.members.is_empty() {
                    return Err(data_set.invalid("DataSet must contain FCDA members"));
                }
                push(&mut sets, compiled)?;
            }
            server.logical_devices[device_index].logical_nodes[node_index].data_sets = sets;
        }
    }
    for (device_index, device) in xml.named(raw, "LDevice").enumerate() {
        let ln0 = xml.one(device, "LN0")?.ok_or(Error::Missing {
            offset: device.offset,
            field: "LN0",
        })?;
        for (node_index, node) in std::iter::once(ln0)
            .chain(xml.named(device, "LN"))
            .enumerate()
        {
            let device = &mut server.logical_devices[device_index];
            let domain = &device.domain;
            let logical_node = &mut device.logical_nodes[node_index];
            reports(xml, node, logical_node, domain, profile, budget)?;
            goose(xml, node, logical_node, profile, budget)?;
        }
    }
    Ok(())
}

fn data_set_member(
    raw: &Node<'_>,
    server: &Server,
    declarations: &[usize],
    budget: &mut Budget,
) -> Result<DataSetMember, Error> {
    let instance = raw
        .attribute("ldInst")
        .ok_or_else(|| raw.unsupported("FCDA without an explicit LD scope"))?;
    budget.lookup(server.logical_devices.len())?;
    let device = declarations
        .binary_search_by(|index| {
            server.logical_devices[*index]
                .declared_instance
                .as_deref()
                .cmp(&Some(instance))
        })
        .ok()
        .map(|position| &server.logical_devices[declarations[position]])
        .ok_or_else(|| unresolved(raw, "FCDA logical device declaration", instance))?;
    let class = raw
        .attribute("lnClass")
        .ok_or_else(|| raw.unsupported("FCDA without an explicit LN scope"))?;
    let prefix = raw.attribute("prefix").unwrap_or("");
    let instance = raw.attribute("lnInst").unwrap_or("");
    let name = budget.join(&[prefix, class, instance])?;
    budget.lookup(device.logical_nodes.len())?;
    let node = device
        .node(&name)
        .ok_or_else(|| unresolved(raw, "FCDA logical node", &name))?;
    let fc: FunctionalConstraint = raw
        .required("fc")?
        .parse()
        .map_err(|_| raw.invalid("unknown FCDA Functional Constraint"))?;
    let object = raw
        .attribute("doName")
        .ok_or_else(|| raw.unsupported("FCDA without an explicit data-object scope"))?;
    let object_path = path(object, raw, budget)?;
    let attribute_path = raw
        .attribute("daName")
        .filter(|value| !value.is_empty())
        .map(|value| path(value, raw, budget))
        .transpose()?
        .unwrap_or_default();
    let mut selected = None;
    let mut selected_index = None;
    let path_length = object_path.len() + attribute_path.len();
    for (position, component) in object_path.iter().chain(attribute_path.iter()).enumerate() {
        let target = if let Some(parent) = selected {
            let parent: &DataNode = parent;
            budget.lookup(parent.children.len())?;
            parent.child(&component.name)
        } else {
            budget.lookup(node.objects.len())?;
            node.object(&component.name)
        }
        .ok_or_else(|| unresolved(raw, "FCDA path component", &component.name))?;
        if (position < object_path.len()) != matches!(target.kind, NodeKind::DataObject { .. }) {
            return Err(raw.invalid("FCDA doName/daName boundary disagrees with the template"));
        }
        match (
            target.array_dimensions.as_ref(),
            component.indices.as_slice(),
        ) {
            ([], [_]) => return Err(raw.invalid("FCDA array index selects a scalar")),
            ([axis], [index]) => {
                if axis.count.is_some_and(|count| *index >= count) {
                    return Err(raw.invalid("FCDA array index is out of range"));
                }
                if selected_index.replace(*index).is_some() {
                    return Err(raw.invalid("FCDA selects more than one array element"));
                }
            }
            ([_], []) if position + 1 < path_length => {
                return Err(raw.invalid("FCDA descends through an unselected array"));
            }
            ([], []) | ([_], []) => {}
            _ => return Err(raw.unsupported("FCDA multidimensional array selection")),
        }
        selected = Some(target);
    }
    if let Some(index) = optional_u32(raw, "ix")? {
        // Part 6 Table 22 requires equality with the index in doName/daName.
        // Never infer an array axis from a separate ix declaration.
        if selected_index != Some(index) {
            return Err(raw.invalid("FCDA ix must match the explicit path array index"));
        }
    }
    let selected = selected.ok_or_else(|| raw.invalid("empty FCDA path"))?;
    if !selected.has_constraint(fc) {
        return Err(raw.invalid("FCDA Functional Constraint does not exist at its target"));
    }
    budget.node::<DataSetMember>()?;
    let mut item = format!("{name}${fc}");
    let mut has_index = false;
    let count = object_path
        .iter()
        .chain(&attribute_path)
        .fold(0usize, |count, component| {
            let next = count + usize::from(has_index) + component.indices.len();
            has_index |= !component.indices.is_empty();
            next
        });
    if count > 64 {
        return Err(raw.invalid("FCDA native selection depth exceeds its limit"));
    }
    let mut steps = Vec::new();
    steps
        .try_reserve_exact(count)
        .map_err(|_| raw.invalid("FCDA selector allocation failed"))?;
    let mut selected_array = false;
    for component in object_path.iter().chain(&attribute_path) {
        if selected_array {
            budget.node::<Entry<'_>>()?;
            steps.push(Selection::Component(Cow::Owned(
                budget.text(&component.name)?.into_string(),
            )));
        } else {
            let size = item
                .len()
                .checked_add(1 + component.name.len())
                .filter(|size| *size <= 255)
                .ok_or_else(|| raw.invalid("FCDA native item exceeds MMS identifier limit"))?;
            item.try_reserve(size - item.len())
                .map_err(|_| raw.invalid("FCDA item allocation failed"))?;
            item.push('$');
            item.push_str(&component.name);
        }
        for index in &component.indices {
            selected_array = true;
            budget.node::<Entry<'_>>()?;
            steps.push(Selection::Index(*index));
        }
        if steps.len() > 64 {
            return Err(raw.invalid("FCDA native selection depth exceeds its limit"));
        }
    }
    let mut alternate_access = None;
    while let Some(selection) = steps.pop() {
        budget.node::<AlternateAccess<'_>>()?;
        let mut entries = Vec::new();
        entries
            .try_reserve_exact(1)
            .map_err(|_| raw.invalid("FCDA access allocation failed"))?;
        entries.push(Entry {
            component_name: None,
            selection,
            nested: alternate_access,
        });
        alternate_access = Some(AlternateAccess { entries });
    }
    Ok(DataSetMember {
        variable: VariableDefinition {
            name: ObjectName::Domain {
                domain: Cow::Owned(budget.text(&device.domain)?.into_string()),
                item: Cow::Owned(budget.text(&item)?.into_string()),
            },
            alternate_access,
        },
    })
}

fn path(value: &str, at: &Node<'_>, budget: &mut Budget) -> Result<Vec<PathComponent>, Error> {
    let mut result = Vec::new();
    for component in value.split('.') {
        let (name, index) = if let Some((name, suffix)) = component.split_once('(') {
            let digits = suffix
                .strip_suffix(')')
                .ok_or_else(|| at.invalid("invalid indexed path component"))?;
            if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
                return Err(at.invalid("invalid array index in path"));
            }
            (
                name,
                Some(
                    digits
                        .parse()
                        .map_err(|_| at.invalid("array path index overflows u32"))?,
                ),
            )
        } else {
            (component, None)
        };
        valid_identifier(name, at)?;
        budget.node::<PathComponent>()?;
        if index.is_some() {
            budget.node::<u32>()?;
        }
        push(
            &mut result,
            PathComponent {
                name: budget.text(name)?,
                indices: index.into_iter().collect(),
            },
        )?;
    }
    Ok(result)
}

fn data_set_index(node: &Node<'_>, logical_node: &LogicalNode) -> Result<Option<usize>, Error> {
    node.attribute("datSet")
        .filter(|name| !name.is_empty())
        .map(|name| {
            logical_node
                .data_sets
                .iter()
                .position(|set| set.name.as_ref() == name)
                .ok_or_else(|| unresolved(node, "control-block data set", name))
        })
        .transpose()
}

fn reports(
    xml: &Document<'_>,
    raw: &Node<'_>,
    node: &mut LogicalNode,
    domain: &str,
    profile: Profile,
    budget: &mut Budget,
) -> Result<(), Error> {
    let mut templates = BTreeSet::new();
    let mut instances = BTreeSet::new();
    for report in xml.named(raw, "ReportControl") {
        let name = identifier(report, "name")?;
        unique(&mut templates, name, report, "report template")?;
        let enabled = xml.one(report, "RptEnabled")?;
        let max = enabled
            .map(|enabled| optional_u32(enabled, "max"))
            .transpose()?
            .flatten()
            .unwrap_or(1);
        if max == 0 {
            return Err(report.invalid("RptEnabled.max must be positive"));
        }
        if profile == Profile::Edition1 && report.attribute("indexed").is_some() {
            return Err(report.unsupported("indexed attribute in Edition 1 SCL"));
        }
        let indexed = boolean(Some(report), "indexed", true)?;
        if !indexed && max != 1 {
            return Err(report.invalid("unindexed report can have only one instance"));
        }
        budget.expanded(max as usize)?;
        budget.search(node.data_sets.len())?;
        let data_set = data_set_index(report, node)?;
        let conf_rev = optional_u32(report, "confRev")?.ok_or(Error::Missing {
            offset: report.offset,
            field: "confRev",
        })?;
        let trigger = xml.one(report, "TrgOps")?;
        let options = xml.one(report, "OptFields")?.ok_or(Error::Missing {
            offset: report.offset,
            field: "OptFields",
        })?;
        if profile == Profile::Edition1
            && (trigger.is_some_and(|trigger| trigger.attribute("gi").is_some())
                || options.attribute("bufOvfl").is_some())
        {
            return Err(report.unsupported("Edition 2 GI/BufOvfl declarations in Edition 1 SCL"));
        }
        let mut clients = Vec::new();
        if let Some(enabled) = enabled {
            for client in xml.named(enabled, "ClientLN") {
                push(&mut clients, client)?;
            }
        }
        if clients.len() > max as usize {
            return Err(report.invalid("ClientLN allocations exceed RptEnabled.max"));
        }
        for number in 1..=max {
            budget.node::<ReportControl>()?;
            let instance_name = if indexed {
                budget.join(&[name, &format!("{number:02}")])?
            } else {
                budget.text(name)?
            };
            if !instances.insert(instance_name.clone()) {
                return Err(Error::Duplicate {
                    offset: report.offset,
                    kind: "report instance",
                    name: instance_name,
                });
            }
            push(
                &mut node.reports,
                ReportControl {
                    name: instance_name,

                    kind: if boolean(Some(report), "buffered", false)? {
                        Kind::Buffered
                    } else {
                        Kind::Unbuffered
                    },
                    data_set: data_set
                        .map(|index| {
                            budget.node::<ReportDataSet>()?;
                            Ok::<_, Error>(ReportDataSet {
                                domain: budget.text(domain)?,
                                logical_node: budget.text(&node.name)?,
                                name: budget.text(&node.data_sets[index].name)?,
                            })
                        })
                        .transpose()?,
                    report_id: report
                        .attribute("rptID")
                        .filter(|value| !value.is_empty())
                        .map(|value| budget.text(value))
                        .transpose()?,
                    evidence: ReportEvidence::Declared {
                        template_name: budget.text(name)?,
                        instance_number: indexed.then_some(number),
                        client: clients
                            .get((number - 1) as usize)
                            .map(|client| report_client(client, budget))
                            .transpose()?,
                    },
                    conf_rev,
                    buffer_time_ms: optional_u32(report, "bufTime")?.unwrap_or(0),
                    integrity_period_ms: optional_u32(report, "intgPd")?.unwrap_or(0),
                    triggers: ReportTriggers {
                        data_change: boolean(trigger, "dchg", false)?,
                        quality_change: boolean(trigger, "qchg", false)?,
                        data_update: boolean(trigger, "dupd", false)?,
                        integrity: boolean(trigger, "period", false)?,
                        general_interrogation: if profile == Profile::Edition1 {
                            None
                        } else {
                            Some(boolean(trigger, "gi", true)?)
                        },
                    },
                    options: ReportOptions {
                        sequence_number: boolean(Some(options), "seqNum", false)?,
                        report_time_stamp: boolean(Some(options), "timeStamp", false)?,
                        reason_for_inclusion: boolean(Some(options), "reasonCode", false)?,
                        data_set_name: boolean(Some(options), "dataSet", false)?,
                        data_reference: boolean(Some(options), "dataRef", false)?,
                        entry_id: boolean(Some(options), "entryID", false)?,
                        conf_rev: boolean(Some(options), "configRef", false)?,
                        buffer_overflow: if profile == Profile::Edition1 {
                            None
                        } else {
                            Some(boolean(Some(options), "bufOvfl", true)?)
                        },
                    },
                },
            )?;
        }
    }
    Ok(())
}

fn goose(
    xml: &Document<'_>,
    raw: &Node<'_>,
    node: &mut LogicalNode,
    profile: Profile,
    budget: &mut Budget,
) -> Result<(), Error> {
    let mut names = BTreeSet::new();
    for control in xml.named(raw, "GSEControl") {
        if raw.name != Some("LN0") {
            return Err(control.invalid("GSEControl must belong to LN0"));
        }
        let name = identifier(control, "name")?;
        unique(&mut names, name, control, "GSEControl")?;
        if control.attribute("type").unwrap_or("GOOSE") != "GOOSE" {
            return Err(control.unsupported("GSSE control"));
        }
        let security = match control.attribute("securityEnable").unwrap_or("None") {
            "None" => GooseSecurity::None,
            "Signature" => GooseSecurity::Signature,
            "SignatureAndEncryption" => GooseSecurity::SignatureAndEncryption,
            _ => return Err(control.invalid("unknown GSEControl securityEnable")),
        };
        if profile == Profile::Edition1
            && (control.attribute("securityEnable").is_some()
                || control.attribute("fixedOffs").is_some())
        {
            return Err(control
                .unsupported("Edition 2 GSE security/fixedOffs declarations in Edition 1 SCL"));
        }
        budget.node::<GooseControl>()?;
        budget.search(node.data_sets.len())?;
        let data_set = data_set_index(control, node)?;
        push(
            &mut node.goose,
            GooseControl {
                name: budget.text(name)?,
                go_id: budget.text(control.required("appID")?)?,
                conf_rev: optional_u32(control, "confRev")?,
                data_set,
                security: (profile != Profile::Edition1).then_some(security),
                fixed_offsets: if profile == Profile::Edition1 {
                    None
                } else {
                    Some(boolean(Some(control), "fixedOffs", false)?)
                },
                addresses: Vec::new(),
            },
        )?;
    }
    Ok(())
}

fn report_client(node: &Node<'_>, budget: &mut Budget) -> Result<DeclaredReportClient, Error> {
    budget.node::<DeclaredReportClient>()?;
    let class = identifier(node, "lnClass")?;
    let instance = node.attribute("lnInst").ok_or(Error::Missing {
        offset: node.offset,
        field: "ClientLN.lnInst",
    })?;
    Ok(DeclaredReportClient {
        ied_name: budget.text(identifier(node, "iedName")?)?,
        access_point: node
            .attribute("apRef")
            .map(|value| budget.text(value))
            .transpose()?,
        logical_device_instance: budget.text(identifier(node, "ldInst")?)?,
        logical_node: budget.join(&[node.attribute("prefix").unwrap_or(""), class, instance])?,
    })
}

pub(super) fn communication(
    xml: &Document<'_>,
    model: &mut Model,
    owners: &BTreeMap<(&str, &str), Option<(usize, usize)>>,
    budget: &mut Budget,
) -> Result<(), Error> {
    let Some(communication) = xml.one(xml.root(), "Communication")? else {
        return Ok(());
    };
    let mut declarations = Vec::new();
    declarations
        .try_reserve_exact(model.servers.len())
        .map_err(|_| Error::AllocationFailed)?;
    for server in &model.servers {
        budget.node::<Box<[usize]>>()?;
        declarations.push(declaration_devices(server, communication, budget)?);
    }
    let mut networks = BTreeSet::new();
    for network in xml.named(communication, "SubNetwork") {
        let network_name = identifier(network, "name")?;
        unique(&mut networks, network_name, network, "SubNetwork")?;
        let mut endpoints = BTreeSet::new();
        for endpoint in xml.named(network, "ConnectedAP") {
            let ied_name = identifier(endpoint, "iedName")?;
            let ap_name = identifier(endpoint, "apName")?;
            if !endpoints.insert((ied_name, ap_name)) {
                return Err(endpoint.invalid("duplicate ConnectedAP within SubNetwork"));
            }
            budget.lookup(owners.len())?;
            let owner = owners
                .get(&(ied_name, ap_name))
                .ok_or_else(|| unresolved(endpoint, "ConnectedAP IED/access point", ap_name))?;
            let Some((server_index, point_index)) = *owner else {
                if xml.named(endpoint, "GSE").next().is_some() {
                    return Err(endpoint.invalid("GSE publisher access point has no server"));
                }
                continue;
            };
            let server = &mut model.servers[server_index];
            let address = parameters(xml, endpoint, budget)?;
            budget.node::<NetworkAddress>()?;
            let address = NetworkAddress {
                subnetwork: budget.text(network_name)?,
                parameters: address,
            };
            let point = &mut server.access_points[point_index];
            push(&mut point.addresses, address)?;
            let mut controls = BTreeSet::new();
            for gse in xml.named(endpoint, "GSE") {
                let instance = identifier(gse, "ldInst")?;
                let name = identifier(gse, "cbName")?;
                if !controls.insert((instance, name)) {
                    return Err(gse.invalid("duplicate GSE binding within ConnectedAP"));
                }
                budget.lookup(server.logical_devices.len())?;
                let index = &declarations[server_index];
                let position = index
                    .binary_search_by(|position| {
                        server.logical_devices[*position]
                            .declared_instance
                            .as_deref()
                            .cmp(&Some(instance))
                    })
                    .map_err(|_| unresolved(gse, "GSE logical device declaration", instance))?;
                let device = &mut server.logical_devices[index[position]];
                budget.lookup(device.logical_nodes.len())?;
                let node_position = device
                    .node_indices
                    .binary_search_by(|index| {
                        device.logical_nodes[*index].name.as_ref().cmp("LLN0")
                    })
                    .map_err(|_| unresolved(gse, "GSE LLN0", "LLN0"))?;
                let node = &mut device.logical_nodes[device.node_indices[node_position]];
                budget.search(node.goose.len())?;
                let control = node
                    .goose
                    .iter_mut()
                    .find(|control| control.name.as_ref() == name)
                    .ok_or_else(|| unresolved(gse, "GSE control", name))?;
                budget.node::<GooseAddress>()?;
                push(
                    &mut control.addresses,
                    GooseAddress {
                        access_point: budget.text(ap_name)?,
                        subnetwork: budget.text(network_name)?,
                        parameters: parameters(xml, gse, budget)?,
                        minimum_time_ms: xml
                            .one(gse, "MinTime")?
                            .map(|node| duration(node, budget))
                            .transpose()?,
                        maximum_time_ms: xml
                            .one(gse, "MaxTime")?
                            .map(|node| duration(node, budget))
                            .transpose()?,
                    },
                )?;
            }
        }
    }
    Ok(())
}

fn parameters(
    xml: &Document<'_>,
    parent: &Node<'_>,
    budget: &mut Budget,
) -> Result<Vec<AddressParameter>, Error> {
    let mut result = Vec::new();
    if let Some(address) = xml.one(parent, "Address")? {
        let mut kinds = BTreeSet::new();
        for parameter in xml.named(address, "P") {
            let kind = parameter.required("type")?;
            unique(&mut kinds, kind, parameter, "address parameter")?;
            let value = parameter.text().trim();
            match kind {
                "IP" if value.parse::<std::net::Ipv4Addr>().is_err() => {
                    return Err(parameter.invalid("invalid IPv4 address"))
                }
                "IPv6" if value.parse::<std::net::Ipv6Addr>().is_err() => {
                    return Err(parameter.invalid("invalid IPv6 address"))
                }
                "IP-SUBNET" | "IP-GATEWAY" if value.parse::<IpAddr>().is_err() => {
                    return Err(parameter.invalid("invalid IP network address"))
                }
                "APPID" if value.len() != 4 || u16::from_str_radix(value, 16).is_err() => {
                    return Err(parameter.invalid("invalid four-digit hexadecimal APPID"))
                }
                "VLAN-ID" if value.len() != 3 || u16::from_str_radix(value, 16).is_err() => {
                    return Err(parameter.invalid("invalid three-digit hexadecimal VLAN-ID"))
                }
                "VLAN-PRIORITY"
                    if !matches!(value, "0" | "1" | "2" | "3" | "4" | "5" | "6" | "7") =>
                {
                    return Err(parameter.invalid("invalid VLAN priority"))
                }
                "MAC-Address" if !mac_address(value) => {
                    return Err(parameter.invalid("invalid six-octet MAC address"))
                }
                _ => {}
            }
            budget.node::<AddressParameter>()?;
            push(
                &mut result,
                AddressParameter {
                    kind: budget.text(kind)?,
                    value: budget.text(value)?,
                },
            )?;
        }
    }
    Ok(result)
}

fn mac_address(value: &str) -> bool {
    let mut count = 0;
    for part in value.split('-') {
        if part.len() != 2 || u8::from_str_radix(part, 16).is_err() {
            return false;
        }
        count += 1;
    }
    count == 6
}

fn duration(node: &Node<'_>, budget: &mut Budget) -> Result<Box<str>, Error> {
    if node.attribute("unit").is_some_and(|value| value != "s")
        || node
            .attribute("multiplier")
            .is_some_and(|value| value != "m")
    {
        return Err(node.invalid("GSE timing must use milliseconds (unit s, multiplier m)"));
    }
    let value = node
        .text()
        .trim()
        .strip_prefix('+')
        .unwrap_or(node.text().trim());
    let mut parts = value.split('.');
    let integer = parts.next().unwrap_or("");
    let fractional = parts.next();
    if !integer.bytes().all(|byte| byte.is_ascii_digit())
        || fractional.is_some_and(|part| !part.bytes().all(|byte| byte.is_ascii_digit()))
        || integer.is_empty() && fractional.is_none_or(str::is_empty)
        || parts.next().is_some()
    {
        return Err(node.invalid("GSE timing must be a non-negative XML decimal"));
    }
    budget.text(value)
}
