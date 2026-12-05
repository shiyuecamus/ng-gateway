//! Complete compact namespace scopes borrow the actual model and never expand array cardinalities.

use super::{Declarations, Prefix};
use crate::{
    engineering::{
        work::Work, DataNode, FunctionalConstraint, LogicalDevice, LogicalNode, NodeKind,
        PathComponent, Server,
    },
    error::ProtocolError,
};
use std::{mem::size_of, ptr};

/// One actual top-level DO owns all template and concrete namespace scopes below it.
pub struct Selection<'a> {
    /// Exact effective MMS domain, independently of ldInst.
    pub domain: &'a str,
    /// Exact declared LN instance name.
    pub logical_node: &'a str,
    /// Exact scalar top-level DO owner.
    pub object: &'a str,
}

/// Scratch, retained descriptors, traversal and final cancellation share one admission envelope.
#[derive(Clone, Copy)]
pub struct Limits {
    /// All path lookup, sorting and namespace extraction share this allowance.
    pub max_work: usize,
    /// Cumulative descriptor, retained-path and scratch allocation admission.
    pub max_bytes: usize,
    /// DO/SDO naming levels and their array axes both consume depth.
    pub max_depth: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_work: 1_000_000,
            max_bytes: 8 * 1024 * 1024,
            max_depth: 64,
        }
    }
}

/// A template applies uniformly except where separately retained concrete DAI evidence exists.
#[derive(Clone, Copy)]
pub enum Position<'model> {
    /// Uniform source defaults remain visible even after every represented position is overridden.
    Template {
        /// Exact unoverridden positions when bounded; zero means no remaining default instances.
        remaining_instances: Option<u64>,
    },
    /// One exact original DAI position, independently of its active setting group.
    Instance {
        /// Exact original object prefix, excluding the final namespace attribute.
        path: &'model [PathComponent],
        /// Unknown symbolic bounds remain evidence and cannot authorize an array element.
        bounds_known: bool,
    },
}

/// One scope retains every named owner and independent array axis without materializing elements.
pub struct Entry<'model> {
    /// Actual DO/SDO owners in full source hierarchy order.
    pub path: Box<[&'model DataNode]>,
    /// Template applicability or exact original concrete indices.
    pub position: Position<'model>,
    /// All four namespace owners extracted from this exact scope.
    pub declarations: Declarations<'model>,
}

/// Only the canonical server traversal can construct complete, immutable object coverage.
pub struct Coverage<'model> {
    root: Declarations<'model>,
    entries: Vec<Entry<'model>>,
    /// Cumulative extraction work for a joined source compiler.
    pub work_used: usize,
    /// Cumulative allocation admission; this is not a process RSS measurement.
    pub reserved_bytes: usize,
}

impl<'model> Coverage<'model> {
    /// Exact concrete root evidence used for LN membership; templates remain separately visible.
    pub fn root(&self) -> &Declarations<'model> {
        &self.root
    }

    /// All DO/SDO templates followed by every distinct actual namespace DAI prefix.
    pub fn entries(&self) -> &[Entry<'model>] {
        &self.entries
    }
}

struct Budget<'a> {
    work: Work<'a>,
    limits: Limits,
    bytes: usize,
}

impl Budget<'_> {
    fn charge(&mut self, bytes: usize) -> Result<(), ProtocolError> {
        self.work.visit(1)?;
        self.bytes = self
            .bytes
            .checked_add(bytes)
            .filter(|total| *total <= self.limits.max_bytes)
            .ok_or(ProtocolError::LimitExceeded {
                resource: "namespace coverage bytes",
                limit: self.limits.max_bytes,
            })?;
        Ok(())
    }

    fn depth(&mut self, path: &[&DataNode]) -> Result<(), ProtocolError> {
        self.work.visit(1 + path.len())?;
        let depth = path.iter().fold(0usize, |total, node| {
            total.saturating_add(1 + node.array_dimensions.len())
        });
        if depth > self.limits.max_depth {
            return Err(ProtocolError::LimitExceeded {
                resource: "namespace coverage depth",
                limit: self.limits.max_depth,
            });
        }
        Ok(())
    }
}

impl Server {
    /// Extract every compact template and explicit namespace override under one actual DO.
    /// SCL syntax, NSD matching and ACSI edition/profile qualification remain separate facts.
    pub fn namespace_coverage<'model>(
        &'model self,
        selection: Selection<'_>,
        additional: &[&'model [PathComponent]],
        limits: Limits,
        checkpoint: &mut dyn FnMut() -> Result<(), ProtocolError>,
    ) -> Result<Coverage<'model>, ProtocolError> {
        if limits.max_bytes == 0 || limits.max_depth == 0 || limits.max_depth > 64 {
            return Err(ProtocolError::InvalidConfiguration(
                "namespace coverage limits",
            ));
        }
        let mut budget = Budget {
            work: Work::new(limits.max_work, checkpoint)?,
            limits,
            bytes: 0,
        };
        budget.charge(size_of::<Coverage<'_>>())?;
        budget.work.visit(selection.domain.len().saturating_mul(
            1 + (usize::BITS - self.logical_devices.len().leading_zeros()) as usize,
        ))?;
        let device = self
            .device(selection.domain)
            .ok_or(ProtocolError::InvalidValue("namespace domain is absent"))?;
        budget
            .work
            .visit(selection.logical_node.len().saturating_mul(
                1 + (usize::BITS - device.logical_nodes.len().leading_zeros()) as usize,
            ))?;
        let logical_node = device
            .node(selection.logical_node)
            .ok_or(ProtocolError::InvalidValue("namespace LN is absent"))?;
        budget.work.visit(selection.object.len().saturating_mul(
            1 + (usize::BITS - logical_node.objects.len().leading_zeros()) as usize,
        ))?;
        let root = logical_node
            .object(selection.object)
            .ok_or(ProtocolError::InvalidValue("namespace object is absent"))?;
        if !matches!(root.kind, NodeKind::DataObject { .. }) || !root.array_dimensions.is_empty() {
            return Err(ProtocolError::InvalidValue(
                "namespace coverage requires a scalar top-level DO",
            ));
        }

        // The complete-path index partitions each LN by its actual top-level DO owner.
        let indices = &logical_node.instance_value_indices;
        let mut range = [0usize; 2];
        for (bound, destination) in range.iter_mut().enumerate() {
            let mut low = 0;
            let mut high = indices.len();
            while low < high {
                budget.work.visit(1)?;
                let middle = low + (high - low) / 2;
                let first = logical_node.instance_values[indices[middle]]
                    .path
                    .first()
                    .ok_or(ProtocolError::InvalidValue("empty indexed instance path"))?;
                budget.work.visit(first.name.len() + root.name.len())?;
                let order = first.name.cmp(&root.name);
                if order.is_lt() || (bound == 1 && order.is_eq()) {
                    low = middle + 1;
                } else {
                    high = middle;
                }
            }
            *destination = low;
        }
        let values = &indices[range[0]..range[1]];
        let mut candidate_count = 0usize;
        for index in values {
            if context_prefix(
                &logical_node.instance_values[*index].path,
                root,
                &mut budget,
            )?
            .is_some()
            {
                candidate_count += 1;
            }
        }
        let mut concrete = Vec::new();
        budget.charge(candidate_count.saturating_mul(size_of::<&[PathComponent]>()))?;
        concrete
            .try_reserve_exact(candidate_count)
            .map_err(|_| ProtocolError::AllocationFailed)?;
        let mut maximum_key_work = 0;
        for index in values {
            let Some(prefix) = context_prefix(
                &logical_node.instance_values[*index].path,
                root,
                &mut budget,
            )?
            else {
                continue;
            };
            let key_work = prefix.iter().fold(1usize, |cost, part| {
                cost.saturating_add(1 + part.name.len() + part.indices.len())
            });
            budget.work.visit(key_work)?;
            maximum_key_work = maximum_key_work.max(key_work);
            concrete.push(prefix);
        }
        // Sorting has a bounded comparison envelope and allocates no secondary payload tree.
        budget.charge(
            additional
                .len()
                .saturating_mul(size_of::<&[PathComponent]>() * 2),
        )?;
        concrete
            .try_reserve_exact(additional.len())
            .map_err(|_| ProtocolError::AllocationFailed)?;
        for prefix in additional {
            budget.work.visit(1 + prefix.len())?;
            if prefix
                .first()
                .is_none_or(|part| part.name.as_ref() != root.name.as_ref())
            {
                return Err(ProtocolError::InvalidValue(
                    "additional namespace scope belongs to another root",
                ));
            }
            maximum_key_work = maximum_key_work.max(prefix.iter().fold(1usize, |cost, part| {
                cost.saturating_add(1 + part.name.len() + part.indices.len())
            }));
            concrete.push(*prefix);
        }
        let comparisons = concrete
            .len()
            .saturating_mul(2 + (usize::BITS - concrete.len().leading_zeros()) as usize);
        budget.work.visit(
            comparisons
                .saturating_mul(maximum_key_work)
                .saturating_mul(2),
        )?;
        concrete.sort_unstable();
        concrete.dedup();

        let mut path = Vec::new();
        let mut frames = Vec::new();
        budget.charge(
            limits
                .max_depth
                .saturating_mul(size_of::<&DataNode>() + size_of::<(&DataNode, usize)>()),
        )?;
        path.try_reserve_exact(limits.max_depth)
            .map_err(|_| ProtocolError::AllocationFailed)?;
        frames
            .try_reserve_exact(limits.max_depth)
            .map_err(|_| ProtocolError::AllocationFailed)?;
        path.push(root);
        frames.push((root, 0usize));
        let mut templates = 1usize;
        while let Some((node, next)) = frames.last_mut() {
            budget.work.visit(1)?;
            if let Some(child) = node.children.get(*next) {
                *next += 1;
                if !matches!(child.kind, NodeKind::DataObject { .. }) {
                    continue;
                }
                path.push(child);
                budget.depth(&path)?;
                templates = templates
                    .checked_add(1)
                    .ok_or(ProtocolError::AllocationFailed)?;
                frames.push((child, 0));
            } else {
                frames.pop();
                path.pop();
            }
        }
        let total = templates
            .checked_add(concrete.len())
            .ok_or(ProtocolError::AllocationFailed)?;
        budget.charge(total.saturating_mul(size_of::<Entry<'_>>()))?;
        let mut entries = Vec::new();
        entries
            .try_reserve_exact(total)
            .map_err(|_| ProtocolError::AllocationFailed)?;
        let root_declarations = Declarations::compile(
            device,
            logical_node,
            root,
            Prefix::Root(&root.name),
            1,
            &mut budget.work,
        )?;
        path.push(root);
        frames.push((root, 0));
        Entry::retain(
            device,
            logical_node,
            &path,
            Position::Template {
                remaining_instances: None,
            },
            &mut budget,
            &mut entries,
        )?;
        while let Some((node, next)) = frames.last_mut() {
            budget.work.visit(1)?;
            if let Some(child) = node.children.get(*next) {
                *next += 1;
                if !matches!(child.kind, NodeKind::DataObject { .. }) {
                    continue;
                }
                path.push(child);
                budget.depth(&path)?;
                Entry::retain(
                    device,
                    logical_node,
                    &path,
                    Position::Template {
                        remaining_instances: None,
                    },
                    &mut budget,
                    &mut entries,
                )?;
                frames.push((child, 0));
            } else {
                frames.pop();
                path.pop();
            }
        }
        budget.charge(templates.saturating_mul(size_of::<usize>()))?;
        let mut template_order = Vec::new();
        template_order
            .try_reserve_exact(templates)
            .map_err(|_| ProtocolError::AllocationFailed)?;
        template_order.extend(0..templates);
        budget.work.visit(
            templates.saturating_mul(2 + (usize::BITS - templates.leading_zeros()) as usize),
        )?;
        template_order
            .sort_unstable_by_key(|index| ptr::from_ref(entries[*index].declarations.object));
        for prefix in concrete {
            path.clear();
            let mut current = root;
            let mut bounds_known = true;
            for (index, component) in prefix.iter().enumerate() {
                budget
                    .work
                    .visit(1 + component.name.len() + component.indices.len())?;
                if index > 0 {
                    budget.work.visit(component.name.len().saturating_mul(
                        (usize::BITS - current.children.len().leading_zeros()) as usize,
                    ))?;
                    current = current
                        .child(&component.name)
                        .ok_or(ProtocolError::InvalidValue("namespace DAI owner is absent"))?;
                }
                if !matches!(current.kind, NodeKind::DataObject { .. })
                    || component.indices.len() != current.array_dimensions.len()
                {
                    return Err(ProtocolError::InvalidValue(
                        "namespace DAI path has no complete DO/SDO owner",
                    ));
                }
                for (index, axis) in component.indices.iter().zip(&current.array_dimensions) {
                    match axis.count {
                        Some(count) if *index >= count => {
                            return Err(ProtocolError::InvalidValue(
                                "namespace DAI index exceeds its declared bound",
                            ))
                        }
                        None => bounds_known = false,
                        Some(_) => {}
                    }
                }
                path.push(current);
                budget.depth(&path)?;
            }
            budget
                .work
                .visit(1 + (usize::BITS - templates.leading_zeros()) as usize)?;
            let template = template_order
                .binary_search_by_key(&ptr::from_ref(current), |index| {
                    ptr::from_ref(entries[*index].declarations.object)
                })
                .map_err(|_| {
                    ProtocolError::InvalidValue("namespace instance has no template owner")
                })?;
            if bounds_known {
                if let Position::Template {
                    remaining_instances: Some(remaining),
                } = &mut entries[template_order[template]].position
                {
                    *remaining = remaining.checked_sub(1).ok_or(ProtocolError::InvalidValue(
                        "namespace overrides exceed template cardinality",
                    ))?;
                }
            }
            Entry::retain(
                device,
                logical_node,
                &path,
                Position::Instance {
                    path: prefix,
                    bounds_known,
                },
                &mut budget,
                &mut entries,
            )?;
        }
        budget.work.finish()?;
        Ok(Coverage {
            root: root_declarations,
            entries,
            work_used: budget.work.consumed(),
            reserved_bytes: budget.bytes,
        })
    }
}

impl<'model> Entry<'model> {
    /// Retain only borrowed original owners after admitting descriptor capacity and extraction work.
    fn retain(
        device: &'model LogicalDevice,
        logical_node: &'model LogicalNode,
        path: &[&'model DataNode],
        position: Position<'model>,
        budget: &mut Budget<'_>,
        entries: &mut Vec<Self>,
    ) -> Result<(), ProtocolError> {
        budget.depth(path)?;
        let object = path.last().copied().ok_or(ProtocolError::InvalidValue(
            "empty namespace coverage owner",
        ))?;
        let position = match position {
            Position::Template { .. } => {
                let mut remaining = Some(1u64);
                let mut empty = false;
                for axis in path.iter().flat_map(|node| node.array_dimensions.iter()) {
                    budget.work.visit(1)?;
                    empty |= axis.count == Some(0);
                    remaining = remaining
                        .zip(axis.count)
                        .and_then(|(total, count)| total.checked_mul(u64::from(count)));
                }
                Position::Template {
                    remaining_instances: if empty { Some(0) } else { remaining },
                }
            }
            instance => instance,
        };
        let prefix = match position {
            Position::Template { .. } => Prefix::Template,
            Position::Instance { path, .. } => Prefix::Concrete(path),
        };
        budget.charge(path.len().saturating_mul(size_of::<&DataNode>()))?;
        let mut retained = Vec::new();
        retained
            .try_reserve_exact(path.len())
            .map_err(|_| ProtocolError::AllocationFailed)?;
        retained.extend_from_slice(path);
        let declarations = Declarations::compile(
            device,
            logical_node,
            object,
            prefix,
            path.len(),
            &mut budget.work,
        )?;
        entries.push(Self {
            path: retained.into_boxed_slice(),
            position,
            declarations,
        });
        Ok(())
    }
}

/// Original DO/SDO context values retain scopes; a coincidentally named BDA is never an owner.
fn context_prefix<'model>(
    path: &'model [PathComponent],
    root: &DataNode,
    budget: &mut Budget<'_>,
) -> Result<Option<&'model [PathComponent]>, ProtocolError> {
    budget.work.visit(1 + path.len())?;
    let Some((attribute, prefix)) = path.split_last() else {
        return Ok(None);
    };
    budget.work.visit(1 + attribute.name.len())?;
    if !matches!(attribute.name.as_ref(), "dataNs" | "cdcNs" | "ctlModel") {
        return Ok(None);
    }
    let mut current = root;
    for component in prefix.iter().skip(1) {
        budget.work.visit(
            1 + component.name.len().saturating_mul(
                1 + (usize::BITS - current.children.len().leading_zeros()) as usize,
            ),
        )?;
        current = current
            .child(&component.name)
            .ok_or(ProtocolError::InvalidValue("namespace DAI owner is absent"))?;
        if !matches!(current.kind, NodeKind::DataObject { .. }) {
            return Ok(None);
        }
    }
    if attribute.name.as_ref() == "ctlModel" {
        budget.work.visit(1 + current.children.len())?;
        let Some(field) = current.child("ctlModel") else {
            return Ok(None);
        };
        if field.functional_constraint != Some(FunctionalConstraint::Cf)
            || !matches!(field.kind, NodeKind::Enumeration { .. })
            || !attribute.indices.is_empty()
        {
            return Ok(None);
        }
    }
    Ok(Some(prefix))
}
