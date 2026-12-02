//! Bounded declaration-order traversal; array elements stay virtual until selected.

use super::view::PageBudget;
use ng_gateway_domain::{
    domain::engineering::{
        AssetInfo, AssetPreview, BrowseDeclaration, BrowseLocation, BrowseNode, BrowsePage,
        BrowseRequest, NodeComponent, ObservedProjection, ReportDataSetView, ReportKind,
        ServerPreview,
    },
    error::engineering::EngineeringError,
};
use ng_gateway_sdk::engineering::AssetDigest;
use ng_proto_iec61850::engineering::{DataNode, Model, NodeKind, Server};
use std::{mem::size_of, ops::Range};

/// Complete traversal input is validated before creating any public node page.
pub(super) struct Browser<'a> {
    /// One immutable source graph; traversal has no locks or IO.
    model: &'a Model,
    /// Digest binds every returned location to its actual original source.
    digest: AssetDigest,
    /// Maximum result count admitted by the owning service.
    maximum_page: usize,
    /// Conservative encoded response bound, charged before allocation.
    maximum_bytes: usize,
}

/// Borrowed address context; names and indices are never reconstructed from display text.
struct DataContext<'a> {
    server: usize,
    domain: &'a str,
    logical_node: &'a str,
    path: &'a [NodeComponent],
}

impl<'a> Browser<'a> {
    /// Bind traversal to one immutable source graph and explicit output budgets.
    pub fn new(
        model: &'a Model,
        digest: AssetDigest,
        maximum_page: usize,
        maximum_bytes: usize,
    ) -> Self {
        Self {
            model,
            digest,
            maximum_page,
            maximum_bytes,
        }
    }

    /// Bounded server identities and declaration counts; neither implies live verification.
    pub fn preview(
        &self,
        asset: AssetInfo,
        offset: usize,
        limit: usize,
    ) -> Result<AssetPreview, EngineeringError> {
        if limit == 0 || limit > self.maximum_page {
            return Err(invalid("preview page exceeds its count budget"));
        }
        let mut budget = PageBudget::new(self.maximum_bytes);
        budget.charge(1024)?;
        budget.charge_text(&asset.imported_by)?;
        let servers = self.model.servers();
        let range = page_range(servers.len(), offset, limit);
        budget.charge(range.len() * size_of::<ServerPreview>())?;
        let mut page = Vec::new();
        page.try_reserve_exact(range.len())
            .map_err(|_| EngineeringError::Capacity("preview node allocation"))?;
        for index in range {
            let server = &servers[index];
            budget.charge(1024)?;
            page.push(ServerPreview {
                index,
                ied_name: server
                    .ied_name
                    .as_deref()
                    .map(|name| budget.text(name))
                    .transpose()?,
                access_point_count: server.access_points.len(),
                logical_device_count: server.logical_devices.len(),
                logical_node_count: server
                    .logical_devices
                    .iter()
                    .map(|device| device.logical_nodes.len())
                    .sum(),
                report_count: server
                    .logical_devices
                    .iter()
                    .flat_map(|device| &device.logical_nodes)
                    .map(|node| node.reports.len())
                    .sum(),
                goose_count: server
                    .logical_devices
                    .iter()
                    .flat_map(|device| &device.logical_nodes)
                    .map(|node| node.goose.len())
                    .sum(),
            });
        }
        Ok(AssetPreview {
            asset,
            total_servers: servers.len(),
            offset,
            servers: page,
        })
    }

    /// Reject oversized or delimiter-bearing input before loading a persisted model.
    pub fn validate_request(
        request: &BrowseRequest,
        maximum_page: usize,
    ) -> Result<(), EngineeringError> {
        if request.limit == 0 || request.limit > maximum_page {
            return Err(invalid("browse page exceeds its count budget"));
        }
        match &request.location {
            BrowseLocation::ReportControls {
                domain,
                logical_node,
                ..
            }
            | BrowseLocation::DataSets {
                domain,
                logical_node,
                ..
            } => {
                identifier(domain)?;
                identifier(logical_node)?;
            }
            BrowseLocation::DataSetMembers {
                domain,
                logical_node,
                data_set,
                ..
            } => {
                identifier(domain)?;
                identifier(logical_node)?;
                identifier(data_set)?;
            }
            BrowseLocation::AccessPoints { .. } | BrowseLocation::LogicalDevices { .. } => {}
            BrowseLocation::NetworkAddresses { access_point, .. }
            | BrowseLocation::AddressParameters { access_point, .. } => identifier(access_point)?,
            BrowseLocation::LogicalNodes { domain, .. } => identifier(domain)?,
            BrowseLocation::Data {
                domain,
                logical_node,
                path,
                ..
            }
            | BrowseLocation::EnumerationValues {
                domain,
                logical_node,
                path,
                ..
            } => {
                identifier(domain)?;
                identifier(logical_node)?;
                if path
                    .iter()
                    .try_fold(0usize, |size, part| {
                        size.checked_add(1 + part.indices.len())
                    })
                    .is_none_or(|size| size > 64)
                {
                    return Err(invalid("browse path exceeds its depth budget"));
                }
                for component in path {
                    identifier(&component.name)?;
                }
            }
        }
        Ok(())
    }

    /// Preserve native order while allocating only the admitted page and concrete paths.
    pub fn page(&self, request: BrowseRequest) -> Result<BrowsePage, EngineeringError> {
        Self::validate_request(&request, self.maximum_page)?;
        let server_index = match &request.location {
            BrowseLocation::ReportControls { server, .. }
            | BrowseLocation::DataSets { server, .. }
            | BrowseLocation::DataSetMembers { server, .. } => *server,
            BrowseLocation::AccessPoints { server }
            | BrowseLocation::NetworkAddresses { server, .. }
            | BrowseLocation::AddressParameters { server, .. }
            | BrowseLocation::LogicalDevices { server }
            | BrowseLocation::LogicalNodes { server, .. }
            | BrowseLocation::Data { server, .. }
            | BrowseLocation::EnumerationValues { server, .. } => *server,
        };
        let server = self
            .model
            .servers()
            .get(server_index)
            .ok_or_else(|| invalid("browse server index is absent"))?;
        let mut budget = PageBudget::new(self.maximum_bytes);
        budget.charge(256)?;
        budget.charge_location(&request.location)?;
        let (total, nodes) = match &request.location {
            BrowseLocation::ReportControls {
                domain,
                logical_node,
                ..
            } => {
                let node = server
                    .device(domain)
                    .and_then(|device| device.node(logical_node))
                    .ok_or_else(|| invalid("report browse LD/LN is absent"))?;
                budget.collect(
                    &node.reports,
                    request.offset,
                    request.limit,
                    |report, budget| {
                        budget.charge(1024)?;
                        let set_owner = report.data_set.as_ref();
                        let set = set_owner.and_then(|owner| {
                            server
                                .device(&owner.domain)
                                .and_then(|device| device.node(&owner.logical_node))
                                .and_then(|node| {
                                    node.data_sets.iter().find(|set| set.name == owner.name)
                                })
                        });
                        Ok(BrowseNode {
                            name: budget.text(&report.name)?,
                            declaration: BrowseDeclaration::ReportControl {
                                report_kind: match report.kind {
                                    ng_proto_iec61850::mms::report::rcb::Kind::Buffered => {
                                        ReportKind::Buffered
                                    }
                                    ng_proto_iec61850::mms::report::rcb::Kind::Unbuffered => {
                                        ReportKind::Unbuffered
                                    }
                                },
                                report_id: report
                                    .report_id
                                    .as_deref()
                                    .map(|id| budget.text(id))
                                    .transpose()?,
                                evidence: budget.report_evidence(&report.evidence)?,
                                conf_rev: report.conf_rev,
                                data_set: set_owner
                                    .map(|owner| {
                                        Ok::<_, EngineeringError>(ReportDataSetView {
                                            domain: budget.text(&owner.domain)?,
                                            logical_node: budget.text(&owner.logical_node)?,
                                            name: budget.text(&owner.name)?,
                                        })
                                    })
                                    .transpose()?,
                            },
                            child_count: Some(set.map_or(0, |set| set.members.len())),
                            target: set
                                .map(|set| {
                                    Ok(BrowseLocation::DataSetMembers {
                                        server: server_index,
                                        domain: budget.text(
                                            &set_owner
                                                .ok_or_else(|| {
                                                    invalid("report data-set owner missing")
                                                })?
                                                .domain,
                                        )?,
                                        logical_node: budget.text(
                                            &set_owner
                                                .ok_or_else(|| {
                                                    invalid("report data-set owner missing")
                                                })?
                                                .logical_node,
                                        )?,
                                        data_set: budget.text(&set.name)?,
                                    })
                                })
                                .transpose()?,
                        })
                    },
                )?
            }
            BrowseLocation::DataSets {
                domain,
                logical_node,
                ..
            } => {
                let node = server
                    .device(domain)
                    .and_then(|device| device.node(logical_node))
                    .ok_or_else(|| invalid("data-set directory owner is absent"))?;
                budget.collect(
                    &node.data_sets,
                    request.offset,
                    request.limit,
                    |set, budget| {
                        budget.charge(512)?;
                        Ok(BrowseNode {
                            name: budget.text(&set.name)?,
                            declaration: BrowseDeclaration::DataSet {
                                observed_deletable: set.observed_deletable,
                            },
                            child_count: Some(set.members.len()),
                            target: Some(BrowseLocation::DataSetMembers {
                                server: server_index,
                                domain: budget.text(domain)?,
                                logical_node: budget.text(logical_node)?,
                                data_set: budget.text(&set.name)?,
                            }),
                        })
                    },
                )?
            }
            BrowseLocation::DataSetMembers {
                domain,
                logical_node,
                data_set,
                ..
            } => {
                let set = server
                    .device(domain)
                    .and_then(|device| device.node(logical_node))
                    .and_then(|node| {
                        node.data_sets
                            .iter()
                            .find(|set| set.name.as_ref() == data_set)
                    })
                    .ok_or_else(|| invalid("data-set browse owner/name is absent"))?;
                let range = page_range(set.members.len(), request.offset, request.limit);
                let mut nodes = budget.nodes(range.len())?;
                for index in range {
                    budget.charge(1024)?;
                    nodes.push(BrowseNode {
                        name: index.to_string(),
                        declaration: BrowseDeclaration::DataSetMember {
                            member_index: index,
                            variable: budget.native_variable(&set.members[index].variable)?,
                        },
                        child_count: Some(0),
                        target: None,
                    });
                }
                (set.members.len(), nodes)
            }
            BrowseLocation::AccessPoints { .. } => budget.collect(
                &server.access_points,
                request.offset,
                request.limit,
                |point, budget| {
                    budget.charge(1024)?;
                    let target = BrowseLocation::NetworkAddresses {
                        server: server_index,
                        access_point: budget.text(&point.name)?,
                    };
                    Ok(BrowseNode {
                        name: budget.text(&point.name)?,
                        declaration: BrowseDeclaration::AccessPoint,
                        child_count: Some(point.addresses.len()),
                        target: Some(target),
                    })
                },
            )?,
            BrowseLocation::NetworkAddresses { access_point, .. } => {
                let point = server
                    .access_points
                    .iter()
                    .find(|point| point.name.as_ref() == access_point)
                    .ok_or_else(|| invalid("browse AP is absent"))?;
                let range = page_range(point.addresses.len(), request.offset, request.limit);
                let mut nodes = budget.nodes(range.len())?;
                for index in range {
                    let address = &point.addresses[index];
                    budget.charge(1024)?;
                    nodes.push(BrowseNode {
                        name: budget.text(&address.subnetwork)?,
                        declaration: BrowseDeclaration::NetworkAddress { index },
                        child_count: Some(address.parameters.len()),
                        target: Some(BrowseLocation::AddressParameters {
                            server: server_index,
                            access_point: budget.text(access_point)?,
                            network: index,
                        }),
                    });
                }
                (point.addresses.len(), nodes)
            }
            BrowseLocation::AddressParameters {
                access_point,
                network,
                ..
            } => {
                let point = server
                    .access_points
                    .iter()
                    .find(|point| point.name.as_ref() == access_point)
                    .ok_or_else(|| invalid("browse AP is absent"))?;
                let address = point
                    .addresses
                    .get(*network)
                    .ok_or_else(|| invalid("browse ConnectedAP address is absent"))?;
                budget.collect(
                    &address.parameters,
                    request.offset,
                    request.limit,
                    |parameter, budget| {
                        budget.charge(1024)?;
                        Ok(BrowseNode {
                            name: budget.text(&parameter.kind)?,
                            declaration: BrowseDeclaration::AddressParameter {
                                value: budget.text(&parameter.value)?,
                            },
                            child_count: Some(0),
                            target: None,
                        })
                    },
                )?
            }
            BrowseLocation::LogicalDevices { .. } => budget.collect(
                &server.logical_devices,
                request.offset,
                request.limit,
                |device, budget| {
                    budget.charge(1024)?;
                    Ok(BrowseNode {
                        name: budget.text(&device.domain)?,
                        declaration: BrowseDeclaration::LogicalDevice {
                            domain: budget.text(&device.domain)?,
                            declared_instance: device
                                .declared_instance
                                .as_deref()
                                .map(|name| budget.text(name))
                                .transpose()?,
                        },
                        child_count: Some(device.logical_nodes.len()),
                        target: Some(BrowseLocation::LogicalNodes {
                            server: server_index,
                            domain: budget.text(&device.domain)?,
                        }),
                    })
                },
            )?,
            BrowseLocation::LogicalNodes { domain, .. } => {
                let device = server
                    .device(domain)
                    .ok_or_else(|| invalid("browse LD instance is absent"))?;
                budget.collect(
                    &device.logical_nodes,
                    request.offset,
                    request.limit,
                    |node, budget| {
                        budget.charge(1024)?;
                        Ok(BrowseNode {
                            name: budget.text(&node.name)?,
                            declaration: BrowseDeclaration::LogicalNode {
                                declared_class: node
                                    .declared_class
                                    .as_deref()
                                    .map(|class| budget.text(class))
                                    .transpose()?,
                            },
                            child_count: Some(node.objects.len()),
                            target: Some(BrowseLocation::Data {
                                server: server_index,
                                domain: budget.text(domain)?,
                                logical_node: budget.text(&node.name)?,
                                path: Vec::new(),
                            }),
                        })
                    },
                )?
            }
            BrowseLocation::Data {
                domain,
                logical_node,
                path,
                ..
            }
            | BrowseLocation::EnumerationValues {
                domain,
                logical_node,
                path,
                ..
            } => {
                let context = DataContext {
                    server: server_index,
                    domain,
                    logical_node,
                    path,
                };
                self.data_page(server, &context, &request, &mut budget)?
            }
        };
        Ok(BrowsePage {
            digest: self.digest,
            location: request.location,
            total,
            offset: request.offset,
            nodes,
        })
    }

    /// Resolve only explicit native names; selecting an array element is mandatory before descent.
    fn data_page(
        &self,
        server: &Server,
        context: &DataContext<'_>,
        request: &BrowseRequest,
        budget: &mut PageBudget,
    ) -> Result<(usize, Vec<BrowseNode>), EngineeringError> {
        let device = server
            .device(context.domain)
            .ok_or_else(|| invalid("browse LD instance is absent"))?;
        let logical_node = device
            .node(context.logical_node)
            .ok_or_else(|| invalid("browse LN is absent"))?;
        let enumerations = matches!(request.location, BrowseLocation::EnumerationValues { .. });
        if context.path.is_empty() {
            if enumerations {
                return Err(invalid(
                    "enum browsing requires a concrete declaration path",
                ));
            }
            return budget.collect(
                &logical_node.objects,
                request.offset,
                request.limit,
                |node, budget| budget.data_node(node, context, &device.domain, None, false),
            );
        }
        let first = &context.path[0];
        let mut node = logical_node
            .object(&first.name)
            .ok_or_else(|| invalid("browse object is absent"))?;
        validate_indices(node, &first.indices)?;
        for (position, component) in context.path.iter().enumerate().skip(1) {
            if node.array_dimensions.len() != context.path[position - 1].indices.len() {
                return Err(invalid(
                    "select a concrete array element before traversing its children",
                ));
            }
            node = node
                .child(&component.name)
                .ok_or_else(|| invalid("browse child declaration is absent"))?;
            validate_indices(node, &component.indices)?;
        }
        let selected_count = context
            .path
            .last()
            .map_or(0, |component| component.indices.len());
        if let Some(axis) = node.array_dimensions.get(selected_count) {
            let count = axis.count.ok_or_else(|| invalid("array cardinality is unresolved; capture verified live type evidence before selecting elements"))?;
            if enumerations {
                return Err(invalid(
                    "select a concrete array element before browsing its enum values",
                ));
            }
            let range = page_range(count as usize, request.offset, request.limit);
            let mut nodes = budget.nodes(range.len())?;
            for index in range {
                nodes.push(budget.data_node(
                    node,
                    context,
                    &device.domain,
                    Some(index as u32),
                    true,
                )?);
            }
            return Ok((count as usize, nodes));
        }
        if enumerations {
            let NodeKind::Enumeration { values, .. } = &node.kind else {
                return Err(invalid("browse target is not an enum"));
            };
            return budget.collect(values, request.offset, request.limit, |value, budget| {
                budget.charge(1024)?;
                Ok(BrowseNode {
                    name: budget.text(&value.label)?,
                    declaration: BrowseDeclaration::EnumerationValue {
                        ordinal: value.ordinal,
                    },
                    child_count: Some(0),
                    target: None,
                })
            });
        }
        budget.collect(
            &node.children,
            request.offset,
            request.limit,
            |child, budget| budget.data_node(child, context, &device.domain, None, false),
        )
    }
}

impl PageBudget {
    fn charge_path(&mut self, path: &[NodeComponent]) -> Result<(), EngineeringError> {
        self.charge(
            path.len()
                .checked_mul(128)
                .ok_or(EngineeringError::Capacity("browse path bytes"))?,
        )?;
        for component in path {
            self.charge_text(&component.name)?;
            self.charge(
                component
                    .indices
                    .len()
                    .checked_mul(32)
                    .ok_or(EngineeringError::Capacity("browse index bytes"))?,
            )?;
        }
        Ok(())
    }

    fn path(&mut self, path: &[NodeComponent]) -> Result<Vec<NodeComponent>, EngineeringError> {
        self.charge_path(path)?;
        Ok(path.to_vec())
    }

    fn charge_location(&mut self, location: &BrowseLocation) -> Result<(), EngineeringError> {
        self.charge(256)?;
        match location {
            BrowseLocation::ReportControls {
                domain,
                logical_node,
                ..
            }
            | BrowseLocation::DataSets {
                domain,
                logical_node,
                ..
            } => {
                self.charge_text(domain)?;
                self.charge_text(logical_node)?;
            }
            BrowseLocation::DataSetMembers {
                domain,
                logical_node,
                data_set,
                ..
            } => {
                self.charge_text(domain)?;
                self.charge_text(logical_node)?;
                self.charge_text(data_set)?;
            }
            BrowseLocation::AccessPoints { .. } | BrowseLocation::LogicalDevices { .. } => {}
            BrowseLocation::NetworkAddresses { access_point, .. }
            | BrowseLocation::AddressParameters { access_point, .. } => {
                self.charge_text(access_point)?
            }
            BrowseLocation::LogicalNodes { domain, .. } => self.charge_text(domain)?,
            BrowseLocation::Data {
                domain,
                logical_node,
                path,
                ..
            }
            | BrowseLocation::EnumerationValues {
                domain,
                logical_node,
                path,
                ..
            } => {
                self.charge_text(domain)?;
                self.charge_text(logical_node)?;
                self.charge_path(path)?;
            }
        }
        Ok(())
    }

    fn nodes(&mut self, count: usize) -> Result<Vec<BrowseNode>, EngineeringError> {
        self.charge(
            count
                .checked_mul(size_of::<BrowseNode>())
                .ok_or(EngineeringError::Capacity("browse node bytes"))?,
        )?;
        let mut nodes = Vec::new();
        nodes
            .try_reserve_exact(count)
            .map_err(|_| EngineeringError::Capacity("browse node allocation"))?;
        Ok(nodes)
    }

    fn collect<T>(
        &mut self,
        items: &[T],
        offset: usize,
        limit: usize,
        mut project: impl FnMut(&T, &mut Self) -> Result<BrowseNode, EngineeringError>,
    ) -> Result<(usize, Vec<BrowseNode>), EngineeringError> {
        let range = page_range(items.len(), offset, limit);
        let mut nodes = self.nodes(range.len())?;
        for item in &items[range] {
            nodes.push(project(item, self)?);
        }
        Ok((items.len(), nodes))
    }

    /// Preserve native type/FC/path when showing a virtual array element.
    fn data_node(
        &mut self,
        node: &DataNode,
        context: &DataContext<'_>,
        domain: &str,
        index: Option<u32>,
        element: bool,
    ) -> Result<BrowseNode, EngineeringError> {
        self.charge(1024)?;
        let parent = if element {
            &context.path[..context.path.len() - 1]
        } else {
            context.path
        };
        self.charge_path(parent)?;
        self.charge(128)?;
        self.charge_text(&node.name)?;
        let mut indices = if element {
            let current = context
                .path
                .last()
                .ok_or_else(|| invalid("array element has no parent path"))?;
            self.charge(
                current
                    .indices
                    .len()
                    .checked_mul(32)
                    .ok_or(EngineeringError::Capacity("browse index bytes"))?,
            )?;
            current.indices.clone()
        } else {
            Vec::new()
        };
        if let Some(index) = index {
            self.charge(32)?;
            indices.push(index);
        }
        let mut path = Vec::with_capacity(parent.len() + 1);
        path.extend_from_slice(parent);
        path.push(NodeComponent {
            name: node.name.to_string(),
            indices: indices.clone(),
        });
        let definition = self.definition(node)?;
        let whole_array = node.array_dimensions.get(indices.len());
        let child_count = whole_array.map_or_else(
            || {
                Some(match &node.kind {
                    NodeKind::Enumeration { values, .. } => values.len(),
                    _ => node.children.len(),
                })
            },
            |axis| axis.count.map(|count| count as usize),
        );
        let target = if child_count.is_some_and(|count| count > 0) {
            self.charge(256)?;
            let domain = self.text(context.domain)?;
            let logical_node = self.text(context.logical_node)?;
            let path = self.path(&path)?;
            Some(
                if whole_array.is_none() && matches!(node.kind, NodeKind::Enumeration { .. }) {
                    BrowseLocation::EnumerationValues {
                        server: context.server,
                        domain,
                        logical_node,
                        path,
                    }
                } else {
                    BrowseLocation::Data {
                        server: context.server,
                        domain,
                        logical_node,
                        path,
                    }
                },
            )
        } else {
            None
        };
        let functional_constraint = node
            .functional_constraint
            .map(|constraint| {
                self.charge(16)?;
                Ok::<_, EngineeringError>(constraint.to_string())
            })
            .transpose()?;
        let name = if let Some(index) = index {
            self.charge(64)?;
            index.to_string()
        } else {
            self.text(&node.name)?
        };
        Ok(BrowseNode {
            name,
            declaration: BrowseDeclaration::Data {
                domain: self.text(domain)?,
                path,
                functional_constraint,
                functional_constraints: node
                    .constraints()
                    .map(|fc| {
                        self.charge(32)?;
                        Ok(fc.to_string())
                    })
                    .collect::<Result<_, EngineeringError>>()?,
                projections: node
                    .projections
                    .iter()
                    .map(|projection| {
                        self.charge(256)?;
                        Ok(ObservedProjection {
                            functional_constraint: projection.functional_constraint.to_string(),
                            array_dimensions: self.dimensions(&projection.array_dimensions)?,
                            structure_packed: projection.structure_packed,
                            component_count: projection.child_order.len(),
                        })
                    })
                    .collect::<Result<_, EngineeringError>>()?,
                definition,
                array_dimensions: self.dimensions(&node.array_dimensions)?,
                indices,
            },
            child_count,
            target,
        })
    }
}

/// Count arithmetic and slice selection never scan a large skipped prefix.
fn page_range(total: usize, offset: usize, limit: usize) -> Range<usize> {
    let start = offset.min(total);
    start..start.saturating_add(limit).min(total)
}

/// Reject delimiters before any native name lookup.
fn identifier(value: &str) -> Result<(), EngineeringError> {
    if value.is_empty()
        || value.len() > 255
        || !value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
    {
        return Err(invalid("browse identifiers must be bounded native names"));
    }
    Ok(())
}

/// Scalar and whole-array addressing never alias element zero.
fn validate_indices(node: &DataNode, indices: &[u32]) -> Result<(), EngineeringError> {
    if indices.len() > node.array_dimensions.len() {
        return Err(invalid("browse indices exceed array dimensions"));
    }
    if indices
        .iter()
        .zip(&node.array_dimensions)
        .any(|(index, axis)| axis.count.is_none_or(|count| *index >= count))
    {
        return Err(invalid("browse array index is out of range"));
    }
    Ok(())
}

/// One input-boundary failure without private graph content in its diagnostic.
fn invalid(reason: &'static str) -> EngineeringError {
    EngineeringError::InvalidInput(reason.into())
}
