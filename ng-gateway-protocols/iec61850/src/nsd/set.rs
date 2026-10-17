//! Exact namespace import and definition-reference closure over explicitly pinned components.
//! Resolution never infers dependencies, chooses a newer release, or grants runtime authority.

use super::namespace::{Binding as NamespaceBinding, Name as NamespaceName};
use super::presence::{Condition, GroupConstraint, Rule, RuleSet, Scope, Usage};
use super::{
    ComponentIdentity, Definition, Dependency, Document, Error, Identity, Kind, NamespaceIdentity,
    Node, Reference,
};
use std::{mem::size_of, ops::Range};

/// One compiler owns the complete namespace/import/reference work and storage envelope.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    /// Maximum data and service namespace bindings in this explicitly pinned set.
    pub max_namespaces: usize,
    /// Maximum import, inheritance and constructed-type path length.
    pub max_depth: usize,
    /// Complete namespace model reservations plus construction/reference scratch.
    pub max_bytes: usize,
    /// Cumulative identity, lookup, reference and cycle-validation work.
    pub max_work: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_namespaces: 64,
            max_depth: 64,
            max_bytes: 64 * 1024 * 1024,
            max_work: 2_000_000,
        }
    }
}

/// A validated set borrows data/service/applicability owners and retains bounded graph indexes.
pub struct NamespaceSet<'a> {
    /// The caller must retain every admitted original model throughout use of this set.
    namespaces: Vec<Data<'a>>,
    /// One exact schema-declared import per namespace; no implicit global namespace exists.
    imports: Vec<Option<usize>>,
    /// Explicit service/applicability/data bindings retain their actual original owners.
    services: Vec<Service<'a>>,
    /// One original parent per enum/LN class; members are never expanded into copied trees.
    ancestry: Vec<Ancestor>,
    /// Conservative complete construction envelope, including the borrowed owners.
    reserved_bytes: usize,
    /// Complete graph construction work, retained for joined outer admission accounting.
    construction_work: usize,
}

/// One chosen service component is qualified against one explicitly pinned data component.
#[derive(Clone, Copy)]
pub struct ServiceBinding<'a> {
    /// The actual immutable ServiceNS, not a caller-supplied namespace coordinate.
    pub service: &'a Document,
    /// The actual ApplicableServiceNS establishing the allowed component combination.
    pub applicability: &'a Document,
    /// Exact admitted data component whose import chain supplies ACSI definitions.
    pub data: &'a ComponentIdentity,
    /// Explicit native mapping primitives, separate from original ACSI BasicType definitions.
    pub primitives: &'a [MappingPrimitive],
}

/// A mapping profile may supply exact octet types absent from the abstract ACSI namespace.
/// These are compiler facts, not evidence of native wire support or instance authority.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MappingPrimitive {
    /// Six octets preserve the IEC 61850-8-1 destination MAC address type.
    Octet6,
    /// Sixteen octets preserve the explicit IP address realization type.
    Octet16,
}

impl MappingPrimitive {
    /// Exact original mapping type names; arbitrary length/prefix matching is not permitted.
    const fn name(self) -> &'static str {
        match self {
            Self::Octet6 => "Octet6",
            Self::Octet16 => "Octet16",
        }
    }
}

/// Mapping primitives have no invented original node; recursive references retain real addresses.
enum TypeTarget {
    Original(Location),
    Mapping,
}

impl TypeTarget {
    /// A recursive type must have an actual admitted original graph owner.
    fn original(self, node: &Node) -> Result<Location, Error> {
        match self {
            Self::Original(location) => Ok(location),
            Self::Mapping => Err(Error::Reference {
                offset: node.offset,
                reason: "mapping primitive cannot own a constructed reference",
            }),
        }
    }
}

/// Service definitions borrow their original arena and one exact data scope.
struct Service<'a> {
    original: &'a Document,
    applicability: &'a Document,
    component: &'a ComponentIdentity,
    data: usize,
    primitives: &'a [MappingPrimitive],
}

/// Role-checked data views borrow their original arenas; no model or type tree is copied.
struct Data<'a> {
    original: &'a Document,
    component: &'a ComponentIdentity,
    dependencies: &'a [Dependency],
    nodes: &'a [Node],
    definitions: &'a [usize],
}

/// A graph address never contains a detached or caller-supplied definition.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Location {
    namespace: usize,
    node: usize,
}

/// A retained lineage index refers only to actual admitted original graph addresses.
struct Ancestor {
    location: Location,
    parent: Option<usize>,
}

/// A lineage walks exact original class owners from the selected definition toward its bases.
/// The complete graph was checked for cycles and bounded depth before this view can exist.
#[derive(Clone)]
pub struct Lineage<'set, 'original> {
    set: &'set NamespaceSet<'original>,
    next: Option<usize>,
}

/// One inherited member retains the exact class and original source that declared it.
/// Several candidates may share a name/ordinal; this evidence never silently overrides them.
pub struct InheritedMember<'original> {
    /// Original member, including its unchanged schema-normalized facts and source offset.
    pub declaration: Definition<'original>,
    /// Actual class/enum owner of the member, distinct from the requested derived class.
    pub declaring_class: Definition<'original>,
    /// Zero identifies a locally declared member; larger values identify original base levels.
    pub depth: usize,
}

/// Member identity uses the protocol semantic key, never an SCL-local type identifier.
#[derive(Clone, Copy)]
pub enum MemberKey<'query> {
    /// One data-object name in an LN inheritance chain.
    DataObject(&'query str),
    /// One signed enumeration ordinal; labels and deprecation facts remain original evidence.
    Literal(i32),
}

/// A complete immutable member query selects one exact namespace and class/enum scope.
pub struct MemberQuery<'query> {
    /// Explicit namespace pins the original import chain.
    pub namespace: &'query NamespaceIdentity,
    /// Enumeration, abstract LN or concrete LN category.
    pub kind: Kind,
    /// Exact original class/enum name.
    pub definition: &'query str,
    /// Protocol member identity, distinct from display labels.
    pub member: MemberKey<'query>,
}

/// Lookup results retain every original candidate; a conflict cannot acquire first-match authority.
pub struct MemberEvidence<'original> {
    candidates: Vec<InheritedMember<'original>>,
    reserved_bytes: usize,
}

/// Missing, unique and conflicting member declarations are different semantic outcomes.
pub enum MemberResolution<'evidence, 'original> {
    /// No matching original exists in the selected complete lineage.
    Missing,
    /// Exactly one original declaration matches; profile/presence/instance rules remain separate.
    Unique(&'evidence InheritedMember<'original>),
    /// All competing declarations remain inspectable; no local/inherited precedence is inferred.
    Conflict(&'evidence [InheritedMember<'original>]),
}

impl<'original> MemberEvidence<'original> {
    /// Borrow all matching original candidates, including inherited provenance and depth.
    pub fn candidates(&self) -> &[InheritedMember<'original>] {
        &self.candidates
    }

    /// Exactly one declaration has no unresolved cross-inheritance member conflict.
    pub fn resolution(&self) -> MemberResolution<'_, 'original> {
        match self.candidates.as_slice() {
            [] => MemberResolution::Missing,
            [candidate] => MemberResolution::Unique(candidate),
            candidates => MemberResolution::Conflict(candidates),
        }
    }

    /// Reservation includes the borrowed set owners and complete result construction.
    pub fn reserved_bytes(&self) -> usize {
        self.reserved_bytes
    }
}

/// Member evidence traverses a validated lineage without allocating or flattening model trees.
pub struct Members<'set, 'original> {
    lineage: Lineage<'set, 'original>,
    class: Option<Definition<'original>>,
    next: Option<usize>,
    depth: usize,
}

impl<'set, 'original> Lineage<'set, 'original> {
    /// Iterate every original candidate in declaration order, local class before inherited bases.
    /// An instance compiler must separately resolve conflicts and evaluate presence/profile rules.
    pub fn members(self) -> Members<'set, 'original> {
        Members {
            lineage: self,
            class: None,
            next: None,
            depth: 0,
        }
    }
}

impl<'original> Iterator for Members<'_, 'original> {
    type Item = InheritedMember<'original>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            if let Some(index) = self.next {
                let class = self.class?;
                self.next = class.document.nodes[index].next_sibling;
                return Some(InheritedMember {
                    declaration: Definition {
                        document: class.document,
                        index,
                    },
                    declaring_class: class,
                    depth: self.depth - 1,
                });
            }
            let class = self.lineage.next()?;
            self.next = class.document.nodes[class.index].first_child;
            self.class = Some(class);
            self.depth += 1;
        }
    }
}

impl<'original> Iterator for Lineage<'_, 'original> {
    type Item = Definition<'original>;

    fn next(&mut self) -> Option<Self::Item> {
        let ancestor = self.set.ancestry.get(self.next?)?;
        self.next = ancestor.parent;
        Some(Definition {
            document: self.set.original(ancestor.location.namespace),
            index: ancestor.location.node,
        })
    }
}

/// Complete original recursive relationships are checked once, without expanding types.
struct Vertex {
    location: Location,
    edges: Range<usize>,
}

/// An explicit iterative DFS frame preserves path/depth and cancellation responsibility.
struct Frame {
    vertex: usize,
    next_edge: usize,
}

/// Work and logical allocation authority are owned by this synchronous compiler operation.
pub(super) struct Budget<'a> {
    pub(super) limits: Limits,
    pub(super) bytes: usize,
    pub(super) work: usize,
    pub(super) checkpoint: &'a mut dyn FnMut() -> Result<(), Error>,
}

impl Budget<'_> {
    pub(super) fn spend(&mut self, amount: usize) -> Result<(), Error> {
        (self.checkpoint)()?;
        self.work = self
            .work
            .checked_add(amount)
            .filter(|work| *work <= self.limits.max_work)
            .ok_or(Error::Capacity {
                resource: "namespace-set work",
                limit: self.limits.max_work,
            })?;
        Ok(())
    }

    pub(super) fn charge(&mut self, bytes: usize) -> Result<(), Error> {
        self.bytes = self
            .bytes
            .checked_add(bytes)
            .filter(|bytes| *bytes <= self.limits.max_bytes)
            .ok_or(Error::Capacity {
                resource: "namespace-set bytes",
                limit: self.limits.max_bytes,
            })?;
        Ok(())
    }

    /// Charge the whole new allocation before growth, retaining the old construction charge.
    pub(super) fn reserve<T>(&mut self, values: &mut Vec<T>, capacity: usize) -> Result<(), Error> {
        if values.capacity() >= capacity {
            return Ok(());
        }
        self.charge(
            capacity
                .checked_mul(size_of::<T>())
                .ok_or(Error::Capacity {
                    resource: "namespace-set allocation",
                    limit: self.limits.max_bytes,
                })?,
        )?;
        values
            .try_reserve_exact(capacity - values.len())
            .map_err(|_| Error::Capacity {
                resource: "namespace-set allocation",
                limit: self.limits.max_bytes,
            })?;
        if values.capacity() > capacity {
            self.charge((values.capacity() - capacity) * size_of::<T>())?;
        }
        Ok(())
    }

    pub(super) fn push<T>(&mut self, values: &mut Vec<T>, value: T) -> Result<(), Error> {
        if values.len() == values.capacity() {
            let capacity = if values.capacity() == 0 {
                4
            } else {
                values.capacity().checked_mul(2).ok_or(Error::Capacity {
                    resource: "namespace-set allocation",
                    limit: self.limits.max_bytes,
                })?
            };
            self.reserve(values, capacity)?;
        }
        values.push(value);
        Ok(())
    }
}

impl<'a> NamespaceSet<'a> {
    /// Retain all exact data arenas under the current cumulative assessment allowance.
    pub(super) fn retain_originals(
        &self,
        budget: &mut Budget<'_>,
    ) -> Result<Vec<&'a Document>, Error> {
        let mut originals = Vec::new();
        let count = self
            .namespaces
            .len()
            .checked_add(self.services.len().saturating_mul(2))
            .ok_or(Error::Capacity {
                resource: "qualification original owner count",
                limit: budget.limits.max_bytes,
            })?;
        budget.reserve(&mut originals, count)?;
        for namespace in &self.namespaces {
            budget.spend(1)?;
            originals.push(namespace.original);
        }
        for service in &self.services {
            budget.spend(2)?;
            originals.extend([service.original, service.applicability]);
        }
        Ok(originals)
    }

    /// Exact arena identities bind subsequent assessed slices to the original graph.
    pub(super) fn has_originals(&self, originals: &[&Document]) -> bool {
        originals.len()
            == self
                .namespaces
                .len()
                .saturating_add(self.services.len().saturating_mul(2))
            && originals
                .iter()
                .copied()
                .zip(
                    self.namespaces
                        .iter()
                        .map(|namespace| namespace.original)
                        .chain(
                            self.services
                                .iter()
                                .flat_map(|service| [service.original, service.applicability]),
                        ),
                )
                .all(|(original, expected)| std::ptr::eq(original, expected))
    }

    /// Only the original component borrowed by this set may establish owner authority.
    pub(super) fn owns_component(&self, component: &ComponentIdentity) -> bool {
        self.namespaces
            .iter()
            .any(|namespace| std::ptr::eq(namespace.component, component))
    }

    /// Validate pinned imports, explicit service applicability and all recursive references.
    pub fn resolve(
        originals: impl IntoIterator<Item = &'a Document>,
        service_bindings: impl IntoIterator<Item = ServiceBinding<'a>>,
        limits: Limits,
        checkpoint: &mut dyn FnMut() -> Result<(), Error>,
    ) -> Result<Self, Error> {
        checkpoint()?;
        if limits.max_namespaces == 0
            || limits.max_namespaces > 256
            || limits.max_depth == 0
            || limits.max_depth > 512
            || limits.max_bytes == 0
            || limits.max_work == 0
        {
            return Err(Error::Invalid {
                offset: 0,
                reason: "invalid namespace-set limits",
            });
        }
        let mut budget = Budget {
            limits,
            bytes: size_of::<Self>(),
            work: 0,
            checkpoint,
        };
        let mut namespaces = Vec::new();
        for namespace in originals {
            budget.spend(1)?;
            if namespaces.len() == limits.max_namespaces {
                return Err(Error::Capacity {
                    resource: "namespace count",
                    limit: limits.max_namespaces,
                });
            }
            budget.charge(namespace.retained_bytes())?;
            let data = namespace.identity.data().ok_or(Error::Invalid {
                offset: namespace.nodes[0].offset,
                reason: "data namespace set received a service or applicability original",
            })?;
            budget.push(
                &mut namespaces,
                Data {
                    original: namespace,
                    component: &data.component,
                    dependencies: &data.dependencies,
                    nodes: &namespace.nodes,
                    definitions: &namespace.definitions,
                },
            )?;
        }
        // An explicitly empty pin set establishes no original. Diagnostic binding
        // remains meaningful and returns Missing; service references still require
        // actual data owners in bind_services below.
        for (index, namespace) in namespaces.iter().enumerate() {
            for other in &namespaces[..index] {
                budget.spend(
                    1 + namespace.component.namespace.id.len() + other.component.namespace.id.len(),
                )?;
                if namespace.component.namespace.id == other.component.namespace.id
                    && namespace.component.namespace.version == other.component.namespace.version
                    && namespace.component.namespace.revision == other.component.namespace.revision
                {
                    return Err(Error::Dependency {
                        offset: namespace.nodes[0].offset,
                        reason: "competing releases or stages for one namespace identity",
                    });
                }
            }
        }
        let mut imports = Vec::new();
        budget.reserve(&mut imports, namespaces.len())?;
        for namespace in &namespaces {
            budget.spend(1)?;
            let dependency = match namespace.dependencies {
                [] => None,
                [dependency] => Some(dependency),
                _ => {
                    return Err(Error::Dependency {
                        offset: namespace.nodes[0].offset,
                        reason: "NSD schema permits one import",
                    })
                }
            };
            let mut selected = None;
            if let Some(dependency) = dependency {
                for (index, candidate) in namespaces.iter().enumerate() {
                    budget.spend(
                        1 + dependency.namespace.id.len() + candidate.component.namespace.id.len(),
                    )?;
                    if candidate.component.namespace == dependency.namespace {
                        selected = Some(index);
                        break;
                    }
                }
                if selected.is_none() {
                    return Err(Error::Dependency {
                        offset: namespace.nodes[0].offset,
                        reason: "exact imported namespace id/version/revision is absent",
                    });
                }
            }
            imports.push(selected);
        }
        for start in 0..namespaces.len() {
            let mut at = Some(start);
            let mut depth = 0;
            while let Some(index) = at {
                budget.spend(1)?;
                depth += 1;
                if depth > namespaces.len() {
                    return Err(Error::Dependency {
                        offset: namespaces[start].nodes[0].offset,
                        reason: "namespace import cycle",
                    });
                }
                if depth > limits.max_depth {
                    return Err(Error::Capacity {
                        resource: "namespace import depth",
                        limit: limits.max_depth,
                    });
                }
                at = imports[index];
            }
        }
        let mut value = Self {
            namespaces,
            imports,
            services: Vec::new(),
            ancestry: Vec::new(),
            reserved_bytes: 0,
            construction_work: 0,
        };
        value.bind_services(service_bindings, &mut budget)?;
        value.validate_definitions(&mut budget)?;
        value.index_ancestry(&mut budget)?;
        value.reserved_bytes = budget.bytes;
        value.construction_work = budget.work;
        (budget.checkpoint)()?;
        Ok(value)
    }

    /// Admit the complete namespace set before a recursive declaration operation begins.
    pub(super) fn assessment_budget<'checkpoint>(
        &self,
        limits: Limits,
        checkpoint: &'checkpoint mut dyn FnMut() -> Result<(), Error>,
    ) -> Result<Budget<'checkpoint>, Error> {
        checkpoint()?;
        if limits.max_work == 0
            || limits.max_bytes == 0
            || limits.max_namespaces == 0
            || limits.max_namespaces > 256
            || limits.max_depth == 0
            || limits.max_depth > 512
        {
            return Err(Error::Invalid {
                offset: 0,
                reason: "invalid namespace assessment limits",
            });
        }
        if self.namespaces.len() + self.services.len() > limits.max_namespaces {
            return Err(Error::Capacity {
                resource: "recursive declaration namespaces",
                limit: limits.max_namespaces,
            });
        }
        let mut budget = Budget {
            limits,
            bytes: self.reserved_bytes,
            work: 0,
            checkpoint,
        };
        budget.charge(size_of::<Budget<'checkpoint>>())?;
        Ok(budget)
    }

    /// Complete reservation includes original models and all validation scratch.
    pub fn construction_work(&self) -> usize {
        self.construction_work
    }

    /// Complete reservation includes original models and all validation scratch.
    pub fn reserved_bytes(&self) -> usize {
        self.reserved_bytes
    }

    /// Bind exact instance namespace coordinates only to this set's explicitly pinned data originals.
    /// Service components, absent revisions and newer releases never acquire implicit authority.
    pub fn bind_namespace_name(
        &self,
        name: NamespaceName<'_>,
        limits: Limits,
        checkpoint: &mut dyn FnMut() -> Result<(), Error>,
    ) -> Result<NamespaceBinding<'a>, Error> {
        checkpoint()?;
        if limits.max_work == 0
            || limits.max_bytes == 0
            || limits.max_namespaces == 0
            || limits.max_namespaces > 256
            || limits.max_depth == 0
            || limits.max_depth > 512
        {
            return Err(Error::Invalid {
                offset: 0,
                reason: "invalid instance namespace binding limits",
            });
        }
        if self.namespaces.len() + self.services.len() > limits.max_namespaces {
            return Err(Error::Capacity {
                resource: "instance namespace binding namespaces",
                limit: limits.max_namespaces,
            });
        }
        let mut budget = Budget {
            limits,
            bytes: self.reserved_bytes,
            work: 0,
            checkpoint,
        };
        budget.charge(size_of::<NamespaceBinding<'a>>())?;
        let result = self.bind_name(name, &mut budget)?;
        (budget.checkpoint)()?;
        Ok(result)
    }

    /// All four declaration levels share the same work/byte/cancellation owner.
    pub(super) fn bind_name(
        &self,
        name: NamespaceName<'_>,
        budget: &mut Budget<'_>,
    ) -> Result<NamespaceBinding<'a>, Error> {
        let mut matched = None;
        for namespace in &self.namespaces {
            budget.spend(
                1usize
                    .saturating_add(name.id.len())
                    .saturating_add(namespace.component.namespace.id.len()),
            )?;
            let coordinate = &namespace.component.namespace;
            if name.id == coordinate.id.as_ref()
                && name.year == coordinate.version
                && name.revision == Some(coordinate.revision)
            {
                let purpose = namespace
                    .original
                    .identity()
                    .data()
                    .and_then(|data| data.purpose);
                if name.transitional != (purpose == Some(super::NamespaceType::Transitional)) {
                    return Err(Error::NamespacePurpose { offset: 0 });
                }
                if matched.replace(namespace.component).is_some() {
                    return Err(Error::Duplicate { offset: 0 });
                }
            }
        }
        Ok(match (name.revision, matched) {
            (None, _) => NamespaceBinding::UnspecifiedRevision,
            (_, Some(component)) => NamespaceBinding::Matched(component),
            _ => NamespaceBinding::Missing,
        })
    }

    /// Bind all declaration namespace levels to actual originals under one cumulative envelope.
    /// This proves declaration/type ownership only, not member conformance or device runtime support.
    pub fn bind_declaration_namespaces<'declaration>(
        &self,
        declaration: &crate::engineering::namespace::Declarations<'declaration>,
        rules: super::namespace::Rules,
        limits: Limits,
        checkpoint: &mut dyn FnMut() -> Result<(), Error>,
    ) -> Result<super::namespace::Declarations<'declaration, 'a>, Error> {
        checkpoint()?;
        if limits.max_work == 0
            || limits.max_bytes == 0
            || limits.max_namespaces == 0
            || limits.max_namespaces > 256
            || limits.max_depth == 0
            || limits.max_depth > 512
        {
            return Err(Error::Invalid {
                offset: 0,
                reason: "invalid declaration namespace binding limits",
            });
        }
        if self.namespaces.len() + self.services.len() > limits.max_namespaces {
            return Err(Error::Capacity {
                resource: "declaration namespace bindings",
                limit: limits.max_namespaces,
            });
        }
        let mut budget = Budget {
            limits,
            bytes: self.reserved_bytes,
            work: 0,
            checkpoint,
        };
        budget.charge(size_of::<super::namespace::Declarations<'declaration, 'a>>())?;
        self.bind_declaration_namespaces_with_budget(declaration, rules, &mut budget)
    }

    /// All four declaration namespace levels retain the joined caller's cumulative authority.
    pub(super) fn bind_declaration_namespaces_with_budget<'declaration>(
        &self,
        declaration: &crate::engineering::namespace::Declarations<'declaration>,
        rules: super::namespace::Rules,
        budget: &mut Budget<'_>,
    ) -> Result<super::namespace::Declarations<'declaration, 'a>, Error> {
        let limits = budget.limits;
        budget.spend(declaration.object_depth.saturating_add(1))?;
        if declaration.object_depth == 0 || declaration.object_depth > limits.max_depth {
            return Err(Error::Capacity {
                resource: "declaration namespace object depth",
                limit: limits.max_depth,
            });
        }
        let ld = self.bind_attribute(
            &declaration.ld,
            super::namespace::Level::LogicalDevice,
            budget,
        )?;
        let ln = match (rules, declaration.ln.resolution) {
            (
                super::namespace::Rules::Iec71Edition2,
                crate::engineering::namespace::Resolution::Absent,
            ) => ld,
            _ => self.bind_attribute(
                &declaration.ln,
                super::namespace::Level::LogicalNode,
                budget,
            )?,
        };
        let data = match (rules, declaration.data.resolution) {
            (
                super::namespace::Rules::Iec71Edition2,
                crate::engineering::namespace::Resolution::Absent,
            ) => ln,
            _ => self.bind_attribute(&declaration.data, super::namespace::Level::Data, budget)?,
        };
        let mut cdc =
            self.bind_attribute(&declaration.cdc, super::namespace::Level::Cdc, budget)?;
        let logical_node_definition = match (ln, declaration.logical_node.declared_class.as_deref())
        {
            (super::namespace::State::Matched { component, .. }, Some(name)) => {
                self.bound_definition(component, Kind::LnClass, name, budget)?
            }
            _ => None,
        };
        let cdc_name = match &declaration.object.kind {
            crate::engineering::NodeKind::DataObject { cdc, .. } => cdc.as_deref(),
            _ => None,
        };
        let cdc_scope = if matches!(
            declaration.cdc.resolution,
            crate::engineering::namespace::Resolution::Absent
        ) {
            data
        } else {
            cdc
        };
        let cdc_definition = match (cdc_scope, cdc_name) {
            (super::namespace::State::Matched { component, .. }, Some(name)) => {
                self.bound_definition(component, Kind::Cdc, name, budget)?
            }
            _ => None,
        };
        if matches!(
            declaration.cdc.resolution,
            crate::engineering::namespace::Resolution::Absent
        ) {
            cdc = match cdc_definition {
                Some(definition) => super::namespace::State::Definition(definition),
                None => super::namespace::State::Unknown {
                    reason: if cdc_name.is_none() {
                        super::namespace::Unknown::MissingType
                    } else {
                        super::namespace::Unknown::MissingDefinition
                    },
                    value: None,
                },
            };
        }
        (budget.checkpoint)()?;
        Ok(super::namespace::Declarations {
            ld,
            ln,
            data,
            cdc,
            logical_node_definition,
            cdc_definition,
        })
    }

    /// Resolve a definition through the same validated import graph as every other namespace query.
    pub(super) fn bound_definition(
        &self,
        component: &ComponentIdentity,
        kind: Kind,
        name: &str,
        budget: &mut Budget<'_>,
    ) -> Result<Option<Definition<'a>>, Error> {
        let mut owner = None;
        for (index, namespace) in self.namespaces.iter().enumerate() {
            budget.spend(1)?;
            if std::ptr::eq(namespace.component, component) {
                owner = Some(index);
            }
        }
        let mut depth = 0;
        let mut at = owner;
        while let Some(index) = at {
            budget.spend(1)?;
            depth += 1;
            if depth > budget.limits.max_depth {
                return Err(Error::Capacity {
                    resource: "namespace definition import depth",
                    limit: budget.limits.max_depth,
                });
            }
            at = self.imports[index];
        }
        Ok(self
            .lookup(owner, kind, name, None, budget)?
            .map(|location| Definition {
                document: self.original(location.namespace),
                index: location.node,
            }))
    }

    /// Original attribute resolution is never converted from missing/unread into an optional value.
    fn bind_attribute<'declaration>(
        &self,
        attribute: &crate::engineering::namespace::Attribute<'declaration>,
        level: super::namespace::Level,
        budget: &mut Budget<'_>,
    ) -> Result<super::namespace::State<'declaration, 'a>, Error> {
        budget.spend(1)?;
        let reason = match attribute.resolution {
            crate::engineering::namespace::Resolution::Absent => {
                super::namespace::Unknown::MissingBase
            }
            crate::engineering::namespace::Resolution::Unspecified => {
                super::namespace::Unknown::UnspecifiedValue
            }
            crate::engineering::namespace::Resolution::Unobserved => {
                super::namespace::Unknown::Unobserved
            }
            crate::engineering::namespace::Resolution::SettingGroupRequired => {
                super::namespace::Unknown::SettingGroup
            }
            crate::engineering::namespace::Resolution::Unique(declaration) => {
                let origin = attribute.origin.ok_or(Error::Reference {
                    offset: 0,
                    reason: "namespace declaration value has no original owner",
                })?;
                budget.spend(
                    declaration
                        .lexical
                        .len()
                        .saturating_mul(4)
                        .saturating_add(1),
                )?;
                let value = super::namespace::Value {
                    declaration,
                    origin,
                    level,
                };
                return Ok(
                    match self.bind_name(
                        NamespaceName::try_from(declaration.lexical.as_ref())?,
                        budget,
                    )? {
                        NamespaceBinding::Matched(component) => {
                            super::namespace::State::Matched { component, value }
                        }
                        NamespaceBinding::UnspecifiedRevision => super::namespace::State::Unknown {
                            reason: super::namespace::Unknown::UnspecifiedRevision,
                            value: Some(value),
                        },
                        NamespaceBinding::Missing => super::namespace::State::Unknown {
                            reason: super::namespace::Unknown::MissingOriginal,
                            value: Some(value),
                        },
                    },
                );
            }
        };
        Ok(super::namespace::State::Unknown {
            reason,
            value: None,
        })
    }

    /// Resolve a declared attribute's type through its actual admitted data/service owner.
    /// Open parameters stay absent and mapping primitives have no invented original definition.
    pub fn field_type(
        &self,
        field: Definition<'a>,
        limits: Limits,
        checkpoint: &mut dyn FnMut() -> Result<(), Error>,
    ) -> Result<Option<Definition<'a>>, Error> {
        checkpoint()?;
        if limits.max_work == 0
            || limits.max_bytes == 0
            || limits.max_namespaces == 0
            || limits.max_namespaces > 256
            || limits.max_depth == 0
            || limits.max_depth > 512
        {
            return Err(Error::Invalid {
                offset: field.offset(),
                reason: "invalid original field type limits",
            });
        }
        if self.namespaces.len() + self.services.len() > limits.max_namespaces {
            return Err(Error::Capacity {
                resource: "field type namespaces",
                limit: limits.max_namespaces,
            });
        }
        if !matches!(
            field.kind(),
            Kind::DataAttribute
                | Kind::SubDataAttribute
                | Kind::ServiceDataAttribute
                | Kind::ServiceParameter
                | Kind::SubDataObject
        ) {
            return Err(Error::Reference {
                offset: field.offset(),
                reason: "type reference needs an actual original attribute",
            });
        }
        let mut budget = Budget {
            limits,
            bytes: self.reserved_bytes,
            work: 0,
            checkpoint,
        };
        budget.charge(size_of::<Option<Definition<'a>>>())?;
        self.field_type_with_budget(field, None, &mut budget)
    }

    /// Continue the canonical graph operation under one cumulative caller budget.
    pub(super) fn field_type_with_budget(
        &self,
        field: Definition<'a>,
        parameter: Option<(Definition<'a>, Definition<'a>)>,
        budget: &mut Budget<'_>,
    ) -> Result<Option<Definition<'a>>, Error> {
        let limits = budget.limits;
        let mut owner = None;
        for index in 0..self.namespaces.len() + self.services.len() {
            budget.spend(1)?;
            if std::ptr::eq(self.original(index), field.document) {
                owner = Some(index);
            }
        }
        let mut owner = owner.ok_or(Error::Reference {
            offset: field.offset(),
            reason: "original field has no admitted owner",
        })?;
        let mut name = field.attribute("type");
        let mut category = field.attribute("typeKind").unwrap_or("BASIC");
        let mut reference = field;
        if let Some((cdc, parameter)) = parameter {
            if !cdc.owned_by(field.document) {
                return Err(Error::Reference {
                    offset: field.offset(),
                    reason: "parameterized field has a foreign CDC owner",
                });
            }
            budget.spend(
                1 + parameter.attribute("underlyingType").map_or(0, str::len)
                    + parameter
                        .attribute("underlyingTypeKind")
                        .map_or(0, str::len)
                    + parameter.attribute("type").map_or(0, str::len),
            )?;
            let parameterized = matches!(cdc.kind(), Kind::Cdc | Kind::ServiceConstructedAttribute)
                && matches!(
                    parameter.kind(),
                    Kind::DataObject
                        | Kind::SubDataObject
                        | Kind::ServiceDataAttribute
                        | Kind::ServiceParameter
                        | Kind::SubDataAttribute
                )
                && parameter.attribute("type") == cdc.attribute("name")
                && (matches!(cdc.attribute("enumParameterized"), Some("true" | "1"))
                    && category == "ENUMERATED"
                    && name.is_none()
                    || matches!(cdc.attribute("typeKindParameterized"), Some("true" | "1"))
                        && matches!(category, "undefined" | "SCSM"));
            if parameterized {
                let mut owned = false;
                for child in cdc.children() {
                    budget.spend(1)?;
                    owned |= child.index == field.index;
                }
                if !owned {
                    return Err(Error::Reference {
                        offset: field.offset(),
                        reason: "parameterized field belongs to another CDC",
                    });
                }
                name = parameter.attribute("underlyingType");
                if matches!(category, "undefined" | "SCSM") {
                    category = parameter
                        .attribute("underlyingTypeKind")
                        .unwrap_or("undefined");
                }
                reference = parameter;
            }
        }
        budget.spend(
            1usize
                .saturating_add(name.map_or(0, str::len))
                .saturating_add(category.len()),
        )?;
        if !reference.owned_by(field.document) {
            let count = self.namespaces.len() + self.services.len();
            budget.spend(count)?;
            owner = (0..count)
                .find(|index| std::ptr::eq(self.original(*index), reference.document))
                .ok_or(Error::Reference {
                    offset: reference.offset(),
                    reason: "parameter type has no admitted original owner",
                })?;
        }
        let mut depth = 0;
        let mut at = Some(self.data_scope(owner));
        while let Some(index) = at {
            budget.spend(1)?;
            depth += 1;
            if depth > limits.max_depth {
                return Err(Error::Capacity {
                    resource: "field type import depth",
                    limit: limits.max_depth,
                });
            }
            at = self.imports[index];
        }
        let result = match (name, category) {
            (None, _) | (_, "undefined") => None,
            (Some(name), _) if field.kind() == Kind::SubDataObject => {
                let location =
                    self.lookup(Some(self.data_scope(owner)), Kind::Cdc, name, None, budget)?;
                location.map(|location| Definition {
                    document: self.original(location.namespace),
                    index: location.node,
                })
            }
            (Some(name), _) => match self.attribute_type(
                owner,
                &reference.document.nodes[reference.index],
                category,
                name,
                budget,
            )? {
                TypeTarget::Original(location) => Some(Definition {
                    document: self.original(location.namespace),
                    index: location.node,
                }),
                TypeTarget::Mapping => None,
            },
        };
        (budget.checkpoint)()?;
        Ok(result)
    }

    /// Assess SCL enum values against the actual original lineage, without comparing local IDs.
    /// Compatible subsets remain distinct from complete original coverage and profile authority.
    pub fn assess_enumeration<'declaration>(
        &self,
        original: Definition<'a>,
        declaration: &'declaration crate::engineering::DataNode,
        limits: Limits,
        checkpoint: &mut dyn FnMut() -> Result<(), Error>,
    ) -> Result<super::instance::Enumeration<'declaration, 'a>, Error> {
        checkpoint()?;
        if limits.max_work == 0
            || limits.max_bytes == 0
            || limits.max_namespaces == 0
            || limits.max_namespaces > 256
            || limits.max_depth == 0
            || limits.max_depth > 512
        {
            return Err(Error::Invalid {
                offset: original.offset(),
                reason: "invalid enum declaration assessment limits",
            });
        }
        if self.namespaces.len() + self.services.len() > limits.max_namespaces {
            return Err(Error::Capacity {
                resource: "enum assessment namespaces",
                limit: limits.max_namespaces,
            });
        }
        let mut budget = Budget {
            limits,
            bytes: self.reserved_bytes,
            work: 0,
            checkpoint,
        };
        budget.charge(size_of::<super::instance::Enumeration<'declaration, 'a>>())?;
        self.assess_enumeration_with_budget(original, declaration, &mut budget)
    }

    /// Continue the canonical graph operation under one cumulative caller budget.
    pub(super) fn assess_enumeration_with_budget<'declaration>(
        &self,
        original: Definition<'a>,
        declaration: &'declaration crate::engineering::DataNode,
        budget: &mut Budget<'_>,
    ) -> Result<super::instance::Enumeration<'declaration, 'a>, Error> {
        let crate::engineering::NodeKind::Enumeration { type_id, values } = &declaration.kind
        else {
            return Err(Error::Reference {
                offset: original.offset(),
                reason: "enum assessment needs an actual declared enum",
            });
        };
        if original.kind() != Kind::Enumeration {
            return Err(Error::Reference {
                offset: original.offset(),
                reason: "enum original has the wrong category",
            });
        }
        let limits = budget.limits;
        let mut owner = None;
        for (index, namespace) in self.namespaces.iter().enumerate() {
            budget.spend(1)?;
            if std::ptr::eq(namespace.original, original.document) {
                owner = Some(index);
            }
        }
        let owner = owner.ok_or(Error::Reference {
            offset: original.offset(),
            reason: "enum original has no admitted data owner",
        })?;
        let location = Location {
            namespace: owner,
            node: original.index,
        };
        budget.spend(1 + self.ancestry.len().max(1).ilog2() as usize)?;
        let index = self
            .ancestry
            .binary_search_by_key(&location, |ancestor| ancestor.location)
            .map_err(|_| Error::Reference {
                offset: original.offset(),
                reason: "enum original has no retained lineage",
            })?;
        let lineage = Lineage {
            set: self,
            next: Some(index),
        };
        for (depth, _) in lineage.clone().enumerate() {
            budget.spend(1)?;
            if depth >= limits.max_depth {
                return Err(Error::Capacity {
                    resource: "enum assessment inheritance depth",
                    limit: limits.max_depth,
                });
            }
        }
        let mut members = Vec::new();
        let mut conflict = false;
        let mut ambiguous = false;
        for (index, value) in values.iter().enumerate() {
            budget.spend(1 + value.label.len())?;
            for other in &values[..index] {
                budget.spend(1)?;
                if other.ordinal == value.ordinal {
                    return Err(Error::Duplicate {
                        offset: original.offset(),
                    });
                }
            }
            let mut originals = Vec::new();
            for candidate in lineage.clone().members() {
                let lexical =
                    candidate
                        .declaration
                        .attribute("literalVal")
                        .ok_or(Error::Reference {
                            offset: candidate.declaration.offset(),
                            reason: "original enum ordinal is absent",
                        })?;
                budget.spend(
                    1usize
                        .saturating_add(lexical.len())
                        .saturating_add(value.label.len())
                        .saturating_add(
                            candidate.declaration.attribute("name").map_or(0, str::len),
                        ),
                )?;
                let ordinal = lexical.parse::<i32>().map_err(|_| Error::Reference {
                    offset: candidate.declaration.offset(),
                    reason: "original enum ordinal is invalid",
                })?;
                if ordinal == value.ordinal {
                    budget.push(&mut originals, candidate.declaration)?;
                }
            }
            let agreement = match originals.as_slice() {
                [candidate] => Some(candidate.attribute("name") == Some(value.label.as_ref())),
                _ => None,
            };
            ambiguous |= originals.len() > 1;
            conflict |= originals.is_empty() || agreement == Some(false);
            budget.push(
                &mut members,
                super::instance::EnumerationMember {
                    value,
                    originals,
                    agreement,
                },
            )?;
        }
        let mut subset = false;
        for candidate in lineage.members() {
            let lexical =
                candidate
                    .declaration
                    .attribute("literalVal")
                    .ok_or(Error::Reference {
                        offset: candidate.declaration.offset(),
                        reason: "original enum ordinal is absent",
                    })?;
            budget.spend(1 + lexical.len())?;
            let ordinal = lexical.parse::<i32>().map_err(|_| Error::Reference {
                offset: candidate.declaration.offset(),
                reason: "original enum ordinal is invalid",
            })?;
            let mut found = false;
            for value in values {
                budget.spend(1)?;
                found |= value.ordinal == ordinal;
            }
            subset |= !found;
        }
        (budget.checkpoint)()?;
        let relationship = if ambiguous {
            super::instance::EnumerationRelationship::OriginalAmbiguity
        } else if conflict {
            super::instance::EnumerationRelationship::Conflict
        } else if subset {
            super::instance::EnumerationRelationship::CompatibleSubset
        } else {
            super::instance::EnumerationRelationship::Equivalent
        };
        Ok(super::instance::Enumeration {
            original,
            local_type_id: type_id,
            members,
            relationship,
            reserved_bytes: budget.bytes,
        })
    }

    /// Borrow the complete original enum/LN lineage in one explicitly selected data scope.
    /// This does not select a member override, evaluate presence, or grant instance authority.
    pub fn lineage(
        &self,
        namespace: &NamespaceIdentity,
        kind: Kind,
        name: &str,
    ) -> Result<Option<Lineage<'_, 'a>>, Error> {
        if !matches!(
            kind,
            Kind::Enumeration | Kind::AbstractLnClass | Kind::LnClass
        ) {
            return Err(Error::Unsupported {
                offset: 0,
                feature: "inheritance view requires an enumeration or LN class",
            });
        }
        let Some(definition) = self.definition(namespace, kind, name, None) else {
            return Ok(None);
        };
        let owner = self
            .namespaces
            .iter()
            .position(|candidate| std::ptr::eq(candidate.original, definition.document))
            .ok_or(Error::Reference {
                offset: definition.offset(),
                reason: "lineage definition has no admitted original owner",
            })?;
        let location = Location {
            namespace: owner,
            node: definition.index,
        };
        let index = self
            .ancestry
            .binary_search_by_key(&location, |ancestor| ancestor.location)
            .map_err(|_| Error::Reference {
                offset: definition.offset(),
                reason: "lineage definition has no retained index",
            })?;
        Ok(Some(Lineage {
            set: self,
            next: Some(index),
        }))
    }

    /// Inspect a complete inherited member with caller-owned work/byte/cancellation authority.
    /// Missing and conflicting evidence remain explicit; neither is promoted into instance support.
    pub fn member(
        &self,
        query: MemberQuery<'_>,
        limits: Limits,
        checkpoint: &mut dyn FnMut() -> Result<(), Error>,
    ) -> Result<MemberEvidence<'a>, Error> {
        checkpoint()?;
        if limits.max_work == 0
            || limits.max_bytes == 0
            || limits.max_depth == 0
            || limits.max_depth > 512
            || limits.max_namespaces == 0
            || limits.max_namespaces > 256
        {
            return Err(Error::Invalid {
                offset: 0,
                reason: "invalid inherited member query limits",
            });
        }
        let mut budget = Budget {
            limits,
            bytes: self.reserved_bytes,
            work: 0,
            checkpoint,
        };
        if self.namespaces.len() + self.services.len() > limits.max_namespaces {
            return Err(Error::Capacity {
                resource: "inherited member query namespaces",
                limit: limits.max_namespaces,
            });
        }
        budget.charge(size_of::<MemberEvidence<'a>>())?;
        for namespace in &self.namespaces {
            budget.spend(
                1 + namespace.component.namespace.id.len()
                    + query.namespace.id.len()
                    + query
                        .definition
                        .len()
                        .saturating_mul(namespace.definitions.len().max(1).ilog2() as usize + 1),
            )?;
        }
        if !matches!(
            (&query.member, query.kind),
            (MemberKey::Literal(_), Kind::Enumeration)
                | (
                    MemberKey::DataObject(_),
                    Kind::AbstractLnClass | Kind::LnClass
                )
        ) {
            return Err(Error::Reference {
                offset: 0,
                reason: "inherited member key disagrees with class category",
            });
        }
        let mut candidates = Vec::new();
        if let Some(lineage) = self.lineage(query.namespace, query.kind, query.definition)? {
            for (depth, class) in lineage.clone().enumerate() {
                budget.spend(1)?;
                if depth >= limits.max_depth {
                    return Err(Error::Capacity {
                        resource: "inherited member query depth",
                        limit: limits.max_depth,
                    });
                }
                budget.spend(1 + class.attribute("name").map_or(0, str::len))?;
            }
            for candidate in lineage.members() {
                let matched = match query.member {
                    MemberKey::DataObject(name) => {
                        budget.spend(
                            1 + name.len()
                                + candidate.declaration.attribute("name").map_or(0, str::len),
                        )?;
                        candidate.declaration.kind() == Kind::DataObject
                            && candidate.declaration.attribute("name") == Some(name)
                    }
                    MemberKey::Literal(ordinal) => {
                        let value = candidate.declaration.attribute("literalVal").ok_or(
                            Error::Reference {
                                offset: candidate.declaration.offset(),
                                reason: "original enumeration member ordinal is absent",
                            },
                        )?;
                        budget.spend(1 + value.len())?;
                        let value = value.parse::<i32>().map_err(|_| Error::Reference {
                            offset: candidate.declaration.offset(),
                            reason: "original enumeration member ordinal is invalid",
                        })?;
                        value == ordinal
                    }
                };
                if matched {
                    budget.push(&mut candidates, candidate)?;
                }
            }
        }
        (budget.checkpoint)()?;
        Ok(MemberEvidence {
            candidates,
            reserved_bytes: budget.bytes,
        })
    }

    /// Compile presence only from a real member and its exact admitted namespace/service scope.
    pub fn presence(
        &self,
        member: Definition<'a>,
        usage: Usage,
        rules: RuleSet,
        limits: Limits,
        checkpoint: &mut dyn FnMut() -> Result<(), Error>,
    ) -> Result<Condition<'a>, Error> {
        checkpoint()?;
        if !matches!(
            member.kind(),
            Kind::DataObject
                | Kind::DataAttribute
                | Kind::SubDataAttribute
                | Kind::SubDataObject
                | Kind::ServiceParameter
                | Kind::ServiceDataAttribute
        ) {
            return Err(Error::Reference {
                offset: member.offset(),
                reason: "presence requires an original object or attribute member",
            });
        }
        if limits.max_work == 0
            || limits.max_bytes == 0
            || limits.max_depth == 0
            || limits.max_depth > 512
            || limits.max_namespaces == 0
            || limits.max_namespaces > 256
        {
            return Err(Error::Invalid {
                offset: member.offset(),
                reason: "invalid presence query limits",
            });
        }
        let mut budget = Budget {
            limits,
            bytes: self.reserved_bytes,
            work: 0,
            checkpoint,
        };
        if self.namespaces.len() + self.services.len() > limits.max_namespaces {
            return Err(Error::Capacity {
                resource: "presence query namespaces",
                limit: limits.max_namespaces,
            });
        }
        budget.charge(size_of::<Condition<'a>>())?;
        let condition = self.compile_presence(member, usage, rules, &mut budget)?;
        (budget.checkpoint)()?;
        Ok(condition)
    }

    /// The query and complete-scope compiler share one cumulative authority envelope.
    fn compile_presence(
        &self,
        member: Definition<'a>,
        usage: Usage,
        rules: RuleSet,
        budget: &mut Budget<'_>,
    ) -> Result<Condition<'a>, Error> {
        let mut owner = None;
        for index in 0..self.namespaces.len() + self.services.len() {
            budget.spend(1)?;
            if std::ptr::eq(self.original(index), member.document) {
                owner = Some(index);
            }
        }
        let owner = owner.ok_or(Error::Reference {
            offset: member.offset(),
            reason: "presence member has no admitted original owner",
        })?;
        let (name, args) = match usage {
            Usage::Normal => (
                member.attribute("presCond").unwrap_or("M"),
                member.attribute("presCondArgs"),
            ),
            Usage::DerivedStatistics => (
                member.attribute("dsPresCond").unwrap_or("M"),
                member.attribute("dsPresCondArgs"),
            ),
        };
        budget.spend(
            1usize
                .saturating_add(name.len())
                .saturating_add(args.map_or(0, str::len).saturating_mul(4)),
        )?;
        let mut depth = 0;
        let mut at = Some(self.data_scope(owner));
        while let Some(index) = at {
            budget.spend(1)?;
            depth += 1;
            if depth > budget.limits.max_depth {
                return Err(Error::Capacity {
                    resource: "presence import depth",
                    limit: budget.limits.max_depth,
                });
            }
            at = self.imports[index];
        }
        let node = &member.document.nodes[member.index];
        let target = self.require(owner, node, Kind::PresenceCondition, name, budget)?;
        let definition = Definition {
            document: self.original(target.namespace),
            index: target.node,
        };
        Condition::try_from((member, definition, usage, rules))
    }

    /// Compile the complete original sibling universe, including every retained LN ancestor.
    /// Competing inherited names require a separately qualified override; none is guessed here.
    pub fn presence_scope(
        &self,
        container: Definition<'a>,
        usage: Usage,
        rules: RuleSet,
        limits: Limits,
        checkpoint: &mut dyn FnMut() -> Result<(), Error>,
    ) -> Result<Scope<'a>, Error> {
        checkpoint()?;
        if limits.max_work == 0
            || limits.max_bytes == 0
            || limits.max_depth == 0
            || limits.max_depth > 512
            || limits.max_namespaces == 0
            || limits.max_namespaces > 256
        {
            return Err(Error::Invalid {
                offset: container.offset(),
                reason: "invalid presence scope limits",
            });
        }
        if self.namespaces.len() + self.services.len() > limits.max_namespaces {
            return Err(Error::Capacity {
                resource: "presence scope namespaces",
                limit: limits.max_namespaces,
            });
        }
        let mut budget = Budget {
            limits,
            bytes: self.reserved_bytes,
            work: 0,
            checkpoint,
        };
        budget.charge(size_of::<Scope<'a>>())?;
        self.presence_scope_with_budget(container, usage, rules, &mut budget)
    }

    /// Continue the canonical graph operation under one cumulative caller budget.
    pub(super) fn presence_scope_with_budget(
        &self,
        container: Definition<'a>,
        usage: Usage,
        rules: RuleSet,
        budget: &mut Budget<'_>,
    ) -> Result<Scope<'a>, Error> {
        let limits = budget.limits;
        let mut owner = None;
        for index in 0..self.namespaces.len() + self.services.len() {
            budget.spend(1)?;
            if std::ptr::eq(self.original(index), container.document) {
                owner = Some(index);
            }
        }
        let owner = owner.ok_or(Error::Reference {
            offset: container.offset(),
            reason: "presence container has no admitted owner",
        })?;
        let kind = match container.kind() {
            Kind::AbstractLnClass | Kind::LnClass => Kind::DataObject,
            Kind::Cdc => Kind::DataAttribute,
            Kind::ConstructedAttribute
            | Kind::ServiceConstructedAttribute
            | Kind::ServiceTypeRealization => Kind::SubDataAttribute,
            _ => {
                return Err(Error::Reference {
                    offset: container.offset(),
                    reason: "presence container has the wrong original category",
                })
            }
        };
        if usage == Usage::DerivedStatistics && kind != Kind::DataObject {
            return Err(Error::Reference {
                offset: container.offset(),
                reason: "statistical scope requires an LN class",
            });
        }
        let mut conditions = Vec::new();
        let mut class = Some(container);
        let mut depth = 0;
        while let Some(original) = class {
            budget.spend(1)?;
            if depth >= limits.max_depth {
                return Err(Error::Capacity {
                    resource: "presence inheritance depth",
                    limit: limits.max_depth,
                });
            }
            depth += 1;
            for member in original.children() {
                budget.spend(1)?;
                if member.kind() == kind
                    || (kind == Kind::DataAttribute && member.kind() == Kind::SubDataObject)
                {
                    let condition = self.compile_presence(member, usage, rules, budget)?;
                    budget.push(&mut conditions, condition)?;
                }
            }
            class = if kind == Kind::DataObject {
                let original_owner = if depth == 1 {
                    owner
                } else {
                    let mut found = None;
                    for (index, data) in self.namespaces.iter().enumerate() {
                        budget.spend(1)?;
                        if std::ptr::eq(data.original, original.document) {
                            found = Some(index);
                        }
                    }
                    found.ok_or(Error::Reference {
                        offset: original.offset(),
                        reason: "presence ancestor lost its original owner",
                    })?
                };
                budget.spend(1 + self.ancestry.len().max(1).ilog2() as usize)?;
                let location = Location {
                    namespace: original_owner,
                    node: original.index,
                };
                let index = self
                    .ancestry
                    .binary_search_by_key(&location, |ancestor| ancestor.location)
                    .map_err(|_| Error::Reference {
                        offset: original.offset(),
                        reason: "presence class lacks its retained ancestry",
                    })?;
                self.ancestry[index].parent.map(|index| {
                    let location = self.ancestry[index].location;
                    Definition {
                        document: self.original(location.namespace),
                        index: location.node,
                    }
                })
            } else {
                None
            };
        }
        if container.kind() == Kind::Cdc {
            for (service_index, service) in self.services.iter().enumerate() {
                budget.spend(1)?;
                if !self.eligible(owner, service_index, budget)? {
                    continue;
                }
                let name = container.attribute("name").ok_or(Error::Reference {
                    offset: container.offset(),
                    reason: "CDC presence container has no name",
                })?;
                budget.spend(
                    1 + name.len().saturating_mul(
                        service.original.definitions.len().max(1).ilog2() as usize + 1,
                    ),
                )?;
                let Some(candidate) = service.original.definition(
                    Kind::ServiceCdc,
                    name,
                    container.attribute("variant"),
                ) else {
                    continue;
                };
                let target = self.lookup(
                    Some(service.data),
                    Kind::Cdc,
                    name,
                    candidate.attribute("variant"),
                    budget,
                )?;
                if !target.is_some_and(|target| {
                    target.namespace == owner && target.node == container.index
                }) {
                    continue;
                }
                for member in candidate.children() {
                    budget.spend(1)?;
                    if member.kind() == Kind::ServiceDataAttribute {
                        let condition = self.compile_presence(member, usage, rules, budget)?;
                        budget.push(&mut conditions, condition)?;
                    }
                }
            }
        }
        let mut sibling_indexes = Vec::new();
        let mut groups: Vec<GroupConstraint> = Vec::new();
        for (index, condition) in conditions.iter().enumerate() {
            let name = condition.member.attribute("name").ok_or(Error::Reference {
                offset: condition.member.offset(),
                reason: "presence member has no name",
            })?;
            let sibling_name = match condition.rule {
                Rule::Sibling { name, .. } | Rule::SiblingMultiple { name } => Some(name),
                _ => None,
            };
            let mut sibling = None;
            for (other_index, other) in conditions.iter().enumerate() {
                let other_name = other.member.attribute("name").unwrap_or("");
                budget.spend(
                    1usize
                        .saturating_add(name.len())
                        .saturating_add(other_name.len())
                        .saturating_add(sibling_name.map_or(0, str::len)),
                )?;
                if index != other_index && name == other_name {
                    return Err(Error::Duplicate {
                        offset: condition.member.offset(),
                    });
                }
                if sibling_name == Some(other_name) {
                    sibling = Some(other_index);
                }
            }
            if sibling_name.is_some() && sibling.is_none() {
                return Err(Error::Reference {
                    offset: condition.member.offset(),
                    reason: "presence sibling is absent from the complete original scope",
                });
            }
            budget.push(&mut sibling_indexes, sibling)?;
            if let Rule::Group {
                condition: rule,
                number,
            } = condition.rule
            {
                let mut group = None;
                for (index, existing) in groups.iter().enumerate() {
                    budget.spend(1)?;
                    if existing.rule == rule && existing.number == number {
                        group = Some(index);
                    }
                }
                let group = match group {
                    Some(index) => index,
                    None => {
                        let index = groups.len();
                        budget.push(
                            &mut groups,
                            GroupConstraint {
                                rule,
                                number,
                                members: Vec::new(),
                            },
                        )?;
                        index
                    }
                };
                budget.push(&mut groups[group].members, index)?;
            }
        }
        let mut required_depth = depth;
        for owner in 0..self.namespaces.len() {
            let mut at = Some(owner);
            let mut import_depth = 0;
            while let Some(index) = at {
                budget.spend(1)?;
                import_depth += 1;
                at = self.imports[index];
            }
            required_depth = required_depth.max(import_depth);
        }
        if required_depth > limits.max_depth {
            return Err(Error::Capacity {
                resource: "presence scope import depth",
                limit: limits.max_depth,
            });
        }
        (budget.checkpoint)()?;
        Ok(Scope {
            container,
            conditions,
            sibling_indexes,
            groups,
            reserved_bytes: budget.bytes,
            namespace_count: self.namespaces.len() + self.services.len(),
            required_depth,
        })
    }

    /// Build a compact parent index after the complete recursive graph has been validated.
    fn index_ancestry(&mut self, budget: &mut Budget<'_>) -> Result<(), Error> {
        for (owner, namespace) in self.namespaces.iter().enumerate() {
            for &node in namespace.definitions {
                budget.spend(1)?;
                if matches!(
                    namespace.nodes[node].kind,
                    Kind::Enumeration | Kind::AbstractLnClass | Kind::LnClass
                ) {
                    budget.push(
                        &mut self.ancestry,
                        Ancestor {
                            location: Location {
                                namespace: owner,
                                node,
                            },
                            parent: None,
                        },
                    )?;
                }
            }
        }
        budget.spend(
            self.ancestry
                .len()
                .saturating_mul(self.ancestry.len().max(1).ilog2() as usize + 1)
                .saturating_mul(2),
        )?;
        self.ancestry
            .sort_unstable_by_key(|ancestor| ancestor.location);
        for index in 0..self.ancestry.len() {
            let location = self.ancestry[index].location;
            let node = &self.original(location.namespace).nodes[location.node];
            budget.spend(1)?;
            let parent = if node.kind == Kind::Enumeration {
                node.attribute("inheritedFrom")
                    .map(|name| {
                        self.require(location.namespace, node, Kind::Enumeration, name, budget)
                    })
                    .transpose()?
            } else if let Some(name) = node.attribute("base") {
                Some(self.require(
                    location.namespace,
                    node,
                    Kind::AbstractLnClass,
                    name,
                    budget,
                )?)
            } else if node.kind == Kind::LnClass && node.truth("isExtension") {
                Some(
                    self.lookup(
                        self.imports[location.namespace],
                        Kind::LnClass,
                        node.required("name")?,
                        None,
                        budget,
                    )?
                    .ok_or(Error::Reference {
                        offset: node.offset,
                        reason: "retained LN extension base is absent",
                    })?,
                )
            } else {
                None
            };
            let parent = parent
                .map(|parent| {
                    budget.spend(self.ancestry.len().max(1).ilog2() as usize + 1)?;
                    self.ancestry
                        .binary_search_by_key(&parent, |ancestor| ancestor.location)
                        .map_err(|_| Error::Reference {
                            offset: node.offset,
                            reason: "inherited original has no retained lineage index",
                        })
                })
                .transpose()?;
            self.ancestry[index].parent = parent;
        }
        Ok(())
    }

    /// Resolve one explicitly selected mapping definition in its admitted service component.
    pub fn service_definition(
        &self,
        service: &ComponentIdentity,
        kind: Kind,
        name: &str,
        variant: Option<&str>,
    ) -> Option<Definition<'a>> {
        self.services
            .iter()
            .find(|candidate| candidate.component == service)
            .and_then(|candidate| candidate.original.definition(kind, name, variant))
    }

    /// Applicability alternatives are predicates over chosen components, never loading requests.
    fn bind_services(
        &mut self,
        bindings: impl IntoIterator<Item = ServiceBinding<'a>>,
        budget: &mut Budget<'_>,
    ) -> Result<(), Error> {
        for binding in bindings {
            budget.spend(1)?;
            if self.namespaces.len() + self.services.len() >= budget.limits.max_namespaces {
                return Err(Error::Capacity {
                    resource: "namespace count",
                    limit: budget.limits.max_namespaces,
                });
            }
            let Identity::Service(component) = &binding.service.identity else {
                return Err(Error::Invalid {
                    offset: binding.service.nodes[0].offset,
                    reason: "service binding requires a ServiceNS original",
                });
            };
            if !matches!(binding.applicability.identity, Identity::Applicability(_)) {
                return Err(Error::Invalid {
                    offset: binding.applicability.nodes[0].offset,
                    reason: "service binding requires an ApplicableServiceNS original",
                });
            }
            let mut data = None;
            for (index, candidate) in self.namespaces.iter().enumerate() {
                budget.spend(
                    1 + candidate.component.namespace.id.len() + binding.data.namespace.id.len(),
                )?;
                if candidate.component == binding.data {
                    data = Some(index);
                }
                if candidate.component.namespace == component.namespace {
                    return Err(Error::Dependency {
                        offset: binding.service.nodes[0].offset,
                        reason: "service namespace collides with a data namespace",
                    });
                }
            }
            let data = data.ok_or(Error::Dependency {
                offset: binding.service.nodes[0].offset,
                reason: "service binding data component is not exactly pinned",
            })?;
            for other in &self.services {
                budget
                    .spend(1 + other.component.namespace.id.len() + component.namespace.id.len())?;
                if other.component.namespace == component.namespace {
                    return Err(Error::Dependency {
                        offset: binding.service.nodes[0].offset,
                        reason: "service namespace has competing bindings or components",
                    });
                }
            }
            let mut selected = None;
            for usage in
                std::iter::successors(binding.applicability.nodes[0].first_child, |index| {
                    binding.applicability.nodes[*index].next_sibling
                })
            {
                let usage = &binding.applicability.nodes[usage];
                budget.spend(1)?;
                if usage.kind != Kind::ServiceUsage {
                    continue;
                }
                let reference = usage.reference.as_ref().ok_or(Error::Reference {
                    offset: usage.offset,
                    reason: "service usage lacks its typed original reference",
                })?;
                if !Self::matches(reference, component, budget)? {
                    continue;
                }
                let mut applicable = false;
                for target in std::iter::successors(usage.first_child, |index| {
                    binding.applicability.nodes[*index].next_sibling
                }) {
                    let target = &binding.applicability.nodes[target];
                    budget.spend(1)?;
                    let reference = target.reference.as_ref().ok_or(Error::Reference {
                        offset: target.offset,
                        reason: "applicability target lacks its typed original reference",
                    })?;
                    applicable |= Self::matches(reference, binding.data, budget)?;
                }
                if applicable && selected.replace(usage.offset).is_some() {
                    return Err(Error::Duplicate {
                        offset: usage.offset,
                    });
                }
            }
            if selected.is_none() {
                return Err(Error::Dependency {
                    offset: binding.applicability.nodes[0].offset,
                    reason:
                        "original applicability does not permit the pinned service/data combination",
                });
            }
            if binding.primitives.len() > 2 {
                return Err(Error::Capacity {
                    resource: "mapping primitive count",
                    limit: 2,
                });
            }
            budget.charge(binding.service.retained_bytes())?;
            budget.charge(std::mem::size_of_val(binding.primitives))?;
            for (index, primitive) in binding.primitives.iter().enumerate() {
                for other in &binding.primitives[..index] {
                    budget.spend(1)?;
                    if primitive == other {
                        return Err(Error::Duplicate {
                            offset: binding.service.nodes[0].offset,
                        });
                    }
                }
                if self
                    .lookup(Some(data), Kind::BasicType, primitive.name(), None, budget)?
                    .is_some()
                {
                    return Err(Error::Reference {
                        offset: binding.service.nodes[0].offset,
                        reason: "mapping primitive may not replace an original ACSI basic type",
                    });
                }
            }
            let mut already_reserved = false;
            for other in &self.services {
                budget.spend(1)?;
                already_reserved |= std::ptr::eq(other.applicability, binding.applicability);
            }
            if !already_reserved {
                budget.charge(binding.applicability.retained_bytes())?;
            }
            budget.push(
                &mut self.services,
                Service {
                    original: binding.service,
                    applicability: binding.applicability,
                    component,
                    data,
                    primitives: binding.primitives,
                },
            )?;
        }
        Ok(())
    }

    /// Match only constraints present in the selected original grammar.
    fn matches(
        reference: &Reference,
        component: &ComponentIdentity,
        budget: &mut Budget<'_>,
    ) -> Result<bool, Error> {
        budget.spend(1 + reference.namespace.id.len() + component.namespace.id.len())?;
        Ok(reference.namespace == component.namespace
            && reference
                .release
                .is_none_or(|release| release == component.release)
            && reference
                .publication_stage
                .is_none_or(|stage| stage == component.publication_stage))
    }

    /// Every graph address resolves to the actual admitted arena, without detached definitions.
    fn original(&self, owner: usize) -> &'a Document {
        if owner < self.namespaces.len() {
            self.namespaces[owner].original
        } else {
            self.services[owner - self.namespaces.len()].original
        }
    }

    /// A service owns one explicit data scope; a data definition owns its existing import scope.
    fn data_scope(&self, owner: usize) -> usize {
        if owner < self.namespaces.len() {
            owner
        } else {
            self.services[owner - self.namespaces.len()].data
        }
    }

    /// Service eligibility follows only the referencing data definition's import chain.
    fn eligible(
        &self,
        owner: usize,
        service: usize,
        budget: &mut Budget<'_>,
    ) -> Result<bool, Error> {
        let mut at = Some(self.data_scope(owner));
        while let Some(index) = at {
            budget.spend(1)?;
            if index == self.services[service].data {
                return Ok(true);
            }
            at = self.imports[index];
        }
        Ok(false)
    }

    /// Resolve only the exact pinned source namespace and its explicit import chain.
    pub fn definition(
        &self,
        namespace: &NamespaceIdentity,
        kind: Kind,
        name: &str,
        variant: Option<&str>,
    ) -> Option<Definition<'a>> {
        let mut at = self
            .namespaces
            .iter()
            .position(|candidate| candidate.component.namespace == *namespace);
        while let Some(index) = at {
            if let Some(definition) = self.namespaces[index]
                .original
                .definition(kind, name, variant)
            {
                return Some(definition);
            }
            at = self.imports[index];
        }
        None
    }

    /// Compiler lookups carry work/cancellation authority; public immutable lookup is bounded.
    fn lookup(
        &self,
        mut at: Option<usize>,
        kind: Kind,
        name: &str,
        variant: Option<&str>,
        budget: &mut Budget<'_>,
    ) -> Result<Option<Location>, Error> {
        while let Some(index) = at {
            let namespace = &self.namespaces[index];
            budget.spend(
                1 + name.len() * (namespace.definitions.len().max(1).ilog2() as usize + 1),
            )?;
            if let Some(definition) = namespace.original.definition(kind, name, variant) {
                return Ok(Some(Location {
                    namespace: index,
                    node: definition.index,
                }));
            }
            at = self.imports[index];
        }
        Ok(None)
    }

    fn require(
        &self,
        owner: usize,
        node: &Node,
        kind: Kind,
        name: &str,
        budget: &mut Budget<'_>,
    ) -> Result<Location, Error> {
        let own = if owner >= self.namespaces.len() {
            let original = self.original(owner);
            budget
                .spend(1 + name.len() * (original.definitions.len().max(1).ilog2() as usize + 1))?;
            original
                .definition(kind, name, None)
                .map(|definition| Location {
                    namespace: owner,
                    node: definition.index,
                })
        } else {
            None
        };
        match own {
            Some(location) => Ok(location),
            None => self
                .lookup(Some(self.data_scope(owner)), kind, name, None, budget)?
                .ok_or(Error::Reference {
                    offset: node.offset,
                    reason: "definition is absent from its exact imported category",
                }),
        }
    }

    /// One explicit realization name must resolve in exactly one applicable service owner.
    fn realization(
        &self,
        owner: usize,
        node: &Node,
        name: &str,
        budget: &mut Budget<'_>,
    ) -> Result<Location, Error> {
        let mut selected = None;
        for (index, service) in self.services.iter().enumerate() {
            if owner >= self.namespaces.len() && owner != self.namespaces.len() + index {
                continue;
            }
            if !self.eligible(owner, index, budget)? {
                continue;
            }
            budget.spend(
                1 + name.len() * (service.original.definitions.len().max(1).ilog2() as usize + 1),
            )?;
            if let Some(definition) =
                service
                    .original
                    .definition(Kind::ServiceTypeRealization, name, None)
            {
                if selected
                    .replace(Location {
                        namespace: self.namespaces.len() + index,
                        node: definition.index,
                    })
                    .is_some()
                {
                    return Err(Error::Reference {
                        offset: node.offset,
                        reason:
                            "realization name is ambiguous across applicable service namespaces",
                    });
                }
            }
        }
        selected.ok_or(Error::Unsupported {
            offset: node.offset,
            feature: "SCSM type requires an explicit service-namespace realization",
        })
    }

    fn validate_definitions(&self, budget: &mut Budget<'_>) -> Result<(), Error> {
        let mut vertices = Vec::new();
        for owner in 0..self.namespaces.len() + self.services.len() {
            let original = self.original(owner);
            for &index in &original.definitions {
                let node = &original.nodes[index];
                budget.spend(1 + node.attributes.len())?;
                let imported = if owner < self.namespaces.len() {
                    self.lookup(
                        self.imports[owner],
                        node.kind,
                        super::key(node, original.format).1,
                        node.attribute("variant"),
                        budget,
                    )?
                } else if matches!(
                    node.kind,
                    Kind::FunctionalConstraint | Kind::PresenceCondition
                ) {
                    self.lookup(
                        Some(self.data_scope(owner)),
                        node.kind,
                        super::key(node, original.format).1,
                        None,
                        budget,
                    )?
                } else if node.kind == Kind::ServiceConstructedAttribute {
                    self.lookup(
                        Some(self.data_scope(owner)),
                        Kind::ConstructedAttribute,
                        node.required("name")?,
                        None,
                        budget,
                    )?
                } else {
                    None
                };
                if imported.is_some() && !(node.kind == Kind::LnClass && node.truth("isExtension"))
                {
                    return Err(Error::Reference {
                        offset: node.offset,
                        reason: "imported definition may not be redefined",
                    });
                }
                if node.kind == Kind::LnClass && node.truth("isExtension") && imported.is_none() {
                    return Err(Error::Reference {
                        offset: node.offset,
                        reason: "LN extension has no imported concrete class",
                    });
                }
                if matches!(
                    node.kind,
                    Kind::Enumeration
                        | Kind::ConstructedAttribute
                        | Kind::Cdc
                        | Kind::AbstractLnClass
                        | Kind::LnClass
                        | Kind::ServiceTypeRealization
                        | Kind::ServiceConstructedAttribute
                        | Kind::ServiceCdc
                ) {
                    budget.push(
                        &mut vertices,
                        Vertex {
                            location: Location {
                                namespace: owner,
                                node: index,
                            },
                            edges: 0..0,
                        },
                    )?;
                }
            }
        }
        // Addresses contain integers only; pre-admit sorting work without creating name copies.
        budget.spend(
            vertices
                .len()
                .saturating_mul(vertices.len().max(1).ilog2() as usize + 1)
                .saturating_mul(2),
        )?;
        vertices.sort_unstable_by_key(|vertex| vertex.location);
        let mut edges = Vec::new();
        for index in 0..vertices.len() {
            let location = vertices[index].location;
            let original = self.original(location.namespace);
            let node = &original.nodes[location.node];
            let start = edges.len();
            if node.kind == Kind::ServiceTypeRealization {
                let realized = node.attribute("realize").ok_or(Error::Unsupported {
                    offset: node.offset,
                    feature: "service realization lacks an explicit ACSI target",
                })?;
                self.require(location.namespace, node, Kind::BasicType, realized, budget)?;
            }
            if node.kind == Kind::ServiceCdc {
                self.validate_service_cdc(location.namespace, node, budget)?;
            }
            if node.kind == Kind::Enumeration {
                if let Some(base) = node.attribute("inheritedFrom") {
                    let target =
                        self.require(location.namespace, node, Kind::Enumeration, base, budget)?;
                    self.edge(target, &vertices, &mut edges, budget)?;
                }
                // Literal positions and signed ordinals belong to the original
                // namespace arena. Inheritance adds a scoped reference, never
                // a copied or implicitly flattened effective enumeration.
                vertices[index].edges = start..edges.len();
                continue;
            }
            if let Some(base) = node.attribute("base") {
                let target = self.require(
                    location.namespace,
                    node,
                    Kind::AbstractLnClass,
                    base,
                    budget,
                )?;
                self.edge(target, &vertices, &mut edges, budget)?;
            }
            if node.kind == Kind::LnClass && node.truth("isExtension") {
                let target = self
                    .lookup(
                        self.imports[location.namespace],
                        Kind::LnClass,
                        node.required("name")?,
                        None,
                        budget,
                    )?
                    .ok_or(Error::Reference {
                        offset: node.offset,
                        reason: "imported LN extension base is absent",
                    })?;
                self.edge(target, &vertices, &mut edges, budget)?;
            }
            for child in std::iter::successors(node.first_child, |child| {
                original.nodes[*child].next_sibling
            }) {
                let field = &original.nodes[child];
                budget.spend(1 + field.attributes.len())?;
                for condition in ["presCond", "dsPresCond"] {
                    if let Some(name) = field
                        .attribute(condition)
                        .or_else(|| (condition == "presCond").then_some("M"))
                    {
                        self.require(
                            location.namespace,
                            field,
                            Kind::PresenceCondition,
                            name,
                            budget,
                        )?;
                    }
                }
                if let Some(fc) = field.attribute("fc") {
                    self.require(
                        location.namespace,
                        field,
                        Kind::FunctionalConstraint,
                        fc,
                        budget,
                    )?;
                }
                if matches!(field.kind, Kind::DataObject | Kind::SubDataObject) {
                    self.cdc_edges(location.namespace, field, &vertices, &mut edges, budget)?;
                } else {
                    let kind = field.attribute("typeKind").unwrap_or("BASIC");
                    if let Some(name) = field.attribute("type") {
                        let target =
                            self.attribute_type(location.namespace, field, kind, name, budget)?;
                        if matches!(kind, "CONSTRUCTED" | "SCSM") {
                            self.edge(target.original(field)?, &vertices, &mut edges, budget)?;
                        }
                    } else if !node.parameterizes(field) {
                        return Err(Error::Reference {
                            offset: field.offset,
                            reason: "open type has no parameterized CDC owner",
                        });
                    }
                }
                if field.kind == Kind::ServiceDataAttribute {
                    self.service_parameter_type(
                        location.namespace,
                        node,
                        field,
                        &vertices,
                        &mut edges,
                        budget,
                    )?;
                }
                if field.truth("isArray") {
                    let size = field
                        .attribute("sizeAttribute")
                        .or_else(|| field.attribute("maxIndexAttribute"));
                    let mut found = false;
                    for sibling in std::iter::successors(node.first_child, |sibling| {
                        original.nodes[*sibling].next_sibling
                    }) {
                        budget.spend(1)?;
                        let sibling = &original.nodes[sibling];
                        if sibling.attribute("name") == size
                            && matches!(
                                sibling.kind,
                                Kind::DataAttribute
                                    | Kind::SubDataAttribute
                                    | Kind::ServiceDataAttribute
                            )
                        {
                            found = true;
                            break;
                        }
                    }
                    if !found {
                        return Err(Error::Reference {
                            offset: field.offset,
                            reason: "array size or maximum-index sibling is absent",
                        });
                    }
                }
            }
            vertices[index].edges = start..edges.len();
        }
        self.validate_cycles(&vertices, &edges, budget)
    }

    fn attribute_type(
        &self,
        owner: usize,
        node: &Node,
        category: &str,
        name: &str,
        budget: &mut Budget<'_>,
    ) -> Result<TypeTarget, Error> {
        let kind = match category {
            "BASIC" => {
                if owner >= self.namespaces.len() {
                    for primitive in self.services[owner - self.namespaces.len()].primitives {
                        budget.spend(1 + name.len())?;
                        if primitive.name() == name {
                            return Ok(TypeTarget::Mapping);
                        }
                    }
                }
                Kind::BasicType
            }
            "ENUMERATED" => Kind::Enumeration,
            "CONSTRUCTED" => {
                if owner >= self.namespaces.len() {
                    let original = self.original(owner);
                    budget.spend(
                        1 + name.len() * (original.definitions.len().max(1).ilog2() as usize + 1),
                    )?;
                    if let Some(definition) =
                        original.definition(Kind::ServiceConstructedAttribute, name, None)
                    {
                        return Ok(TypeTarget::Original(Location {
                            namespace: owner,
                            node: definition.index,
                        }));
                    }
                }
                Kind::ConstructedAttribute
            }
            "SCSM" => {
                return self
                    .realization(owner, node, name, budget)
                    .map(TypeTarget::Original)
            }
            _ => {
                return Err(Error::Reference {
                    offset: node.offset,
                    reason: "undefined category cannot resolve a concrete type",
                })
            }
        };
        self.require(owner, node, kind, name, budget)
            .map(TypeTarget::Original)
    }

    /// A service extends an existing exact CDC variant; original data fields remain immutable.
    fn validate_service_cdc(
        &self,
        owner: usize,
        node: &Node,
        budget: &mut Budget<'_>,
    ) -> Result<(), Error> {
        let target = self
            .lookup(
                Some(self.data_scope(owner)),
                Kind::Cdc,
                node.required("cdc")?,
                node.attribute("variant"),
                budget,
            )?
            .ok_or(Error::Reference {
                offset: node.offset,
                reason: "service CDC target or variant is absent from its pinned data scope",
            })?;
        let data = self.original(target.namespace);
        let cdc = &data.nodes[target.node];
        for field in std::iter::successors(node.first_child, |index| {
            self.original(owner).nodes[*index].next_sibling
        }) {
            let field = &self.original(owner).nodes[field];
            for other in
                std::iter::successors(cdc.first_child, |index| data.nodes[*index].next_sibling)
            {
                let other = &data.nodes[other];
                budget.spend(
                    1 + field.attribute("name").map_or(0, str::len)
                        + other.attribute("name").map_or(0, str::len),
                )?;
                if matches!(other.kind, Kind::DataAttribute | Kind::SubDataObject)
                    && other.attribute("name") == field.attribute("name")
                {
                    return Err(Error::Reference {
                        offset: field.offset,
                        reason: "service CDC may not replace an original data field",
                    });
                }
            }
        }
        Ok(())
    }

    /// Preserve an open underlying parameter while checking every actual supplied category/type.
    fn service_parameter_type(
        &self,
        owner: usize,
        parent: &Node,
        field: &Node,
        vertices: &[Vertex],
        edges: &mut Vec<usize>,
        budget: &mut Budget<'_>,
    ) -> Result<(), Error> {
        let category = field.attribute("underlyingTypeKind");
        let name = field.attribute("underlyingType");
        if category.is_none() && name.is_none() {
            return Ok(());
        }
        if field.attribute("typeKind") != Some("CONSTRUCTED") {
            return Err(Error::Reference {
                offset: field.offset,
                reason: "service underlying parameter requires a constructed service type",
            });
        }
        let target = self
            .attribute_type(owner, field, "CONSTRUCTED", field.required("type")?, budget)?
            .original(field)?;
        let original = self.original(target.namespace);
        let constructed = &original.nodes[target.node];
        if constructed.kind != Kind::ServiceConstructedAttribute
            || !constructed.truth("typeKindParameterized")
        {
            return Err(Error::Reference {
                offset: field.offset,
                reason: "service underlying type has no parameterized service owner",
            });
        }
        let mut open = false;
        for child in std::iter::successors(constructed.first_child, |index| {
            original.nodes[*index].next_sibling
        }) {
            budget.spend(1)?;
            let child = &original.nodes[child];
            open |= child.attribute("type").is_none() && constructed.parameterizes(child);
        }
        if !open {
            return Err(Error::Reference {
                offset: field.offset,
                reason: "service parameterized type has no original open slot",
            });
        }
        let category = category.ok_or(Error::Reference {
            offset: field.offset,
            reason: "service underlying type requires an explicit category",
        })?;
        let cdc = self
            .lookup(
                Some(self.data_scope(owner)),
                Kind::Cdc,
                parent.required("cdc")?,
                parent.attribute("variant"),
                budget,
            )?
            .ok_or(Error::Reference {
                offset: parent.offset,
                reason: "service parameter CDC target is absent",
            })?;
        let data = self.original(cdc.namespace);
        let mut control = None;
        for child in std::iter::successors(data.nodes[cdc.node].first_child, |index| {
            data.nodes[*index].next_sibling
        }) {
            budget.spend(1)?;
            let child = &data.nodes[child];
            if child.kind == Kind::ServiceParameter && child.attribute("name") == Some("ctlVal") {
                control = Some(child);
            }
        }
        let control = control.ok_or(Error::Reference {
            offset: field.offset,
            reason: "service specialization has no original ACSI ctlVal parameter",
        })?;
        if control.attribute("typeKind").unwrap_or("BASIC") != category
            || control
                .attribute("type")
                .is_some_and(|fixed| Some(fixed) != name)
        {
            return Err(Error::Reference {
                offset: field.offset,
                reason: "service control specialization contradicts the original ACSI parameter",
            });
        }
        if let Some(name) = name {
            if !(category == "ENUMERATED" && name == "EnumDA") {
                let target = self.attribute_type(owner, field, category, name, budget)?;
                if matches!(category, "CONSTRUCTED" | "SCSM") {
                    self.edge(target.original(field)?, vertices, edges, budget)?;
                }
            }
        }
        Ok(())
    }

    /// A CDC name can have several explicit variants; every variant's reference graph is checked.
    fn cdc_edges(
        &self,
        owner: usize,
        node: &Node,
        vertices: &[Vertex],
        edges: &mut Vec<usize>,
        budget: &mut Budget<'_>,
    ) -> Result<(), Error> {
        let name = node.required("type")?;
        let mut at = Some(self.data_scope(owner));
        while let Some(index) = at {
            let namespace = &self.namespaces[index];
            budget.spend(
                1 + name.len() * (namespace.definitions.len().max(1).ilog2() as usize + 1),
            )?;
            let start = namespace.definitions.partition_point(|definition| {
                let key = super::key(&namespace.nodes[*definition], namespace.original.format);
                (key.0, key.1) < (Kind::Cdc, name)
            });
            let mut found = false;
            for &definition in &namespace.definitions[start..] {
                budget.spend(1)?;
                let candidate = &namespace.nodes[definition];
                if (candidate.kind, candidate.attribute("name")) != (Kind::Cdc, Some(name)) {
                    break;
                }
                found = true;
                self.edge(
                    Location {
                        namespace: index,
                        node: definition,
                    },
                    vertices,
                    edges,
                    budget,
                )?;
                if let Some(control_type) = node.attribute("underlyingControlType") {
                    let mut control = None;
                    for child in std::iter::successors(candidate.first_child, |child| {
                        namespace.nodes[*child].next_sibling
                    }) {
                        budget.spend(1)?;
                        let parameter = &namespace.nodes[child];
                        if parameter.kind == Kind::ServiceParameter
                            && parameter.attribute("name") == Some("ctlVal")
                        {
                            control = Some(parameter);
                            break;
                        }
                    }
                    let control = control.ok_or(Error::Reference {
                        offset: node.offset,
                        reason: "separate control type requires the CDC's original ctlVal service parameter",
                    })?;
                    if control.attribute("type").is_some() {
                        return Err(Error::Reference {
                            offset: node.offset,
                            reason: "a fixed control parameter cannot be specialized",
                        });
                    }
                    if !candidate.truth("enumParameterized")
                        || control.attribute("typeKind") != Some("ENUMERATED")
                    {
                        return Err(Error::Unsupported {
                            offset: node.offset,
                            feature: "separate non-enumerated control-type specialization",
                        });
                    }
                    // B5 separates the control enum from the status enum. Only
                    // the original open ctlVal slot establishes this category;
                    // the status type and unrelated global definitions do not.
                    if control_type != "EnumDA" {
                        self.attribute_type(owner, node, "ENUMERATED", control_type, budget)?;
                    }
                }
                match (
                    node.attribute("underlyingType"),
                    node.attribute("underlyingTypeKind"),
                ) {
                    (None, None) => {} // The original remains open; an instance must specialize it.
                    (None, Some(kind)) => {
                        // A tracking DO such as LTRK.EncTrk fixes ENUMERATED
                        // while its actual enum is supplied by the tracked instance.
                        // Preserve this open slot; validation is not specialization.
                        if !(candidate.truth("typeKindParameterized")
                            || candidate.truth("enumParameterized") && kind == "ENUMERATED")
                        {
                            return Err(Error::Reference {
                                offset: node.offset,
                                reason: "open underlying category lacks a parameterized CDC",
                            });
                        }
                    }
                    (Some(name), kind) => {
                        let kind = if candidate.truth("enumParameterized") {
                            if kind.is_some_and(|kind| kind != "ENUMERATED") {
                                return Err(Error::Reference { offset: node.offset, reason: "enum-parameterized CDC requires an enumerated underlying type" });
                            }
                            "ENUMERATED"
                        } else if candidate.truth("typeKindParameterized") {
                            kind.ok_or(Error::Reference {
                                offset: node.offset,
                                reason: "type-open CDC requires an explicit underlying category",
                            })?
                        } else {
                            return Err(Error::Reference {
                                offset: node.offset,
                                reason: "non-parameterized CDC cannot accept an underlying type",
                            });
                        };
                        if name == "EnumDA" && kind == "ENUMERATED" {
                            // IEC TS 61850-7-7:2018 7.3.4 defines EnumDA as
                            // an implementation-resolved enumeration keyword.
                            // Its parameterized CDC was checked above; no named
                            // enum is synthesized and instance binding remains open.
                            continue;
                        }
                        let target = self.attribute_type(owner, node, kind, name, budget)?;
                        if matches!(kind, "CONSTRUCTED" | "SCSM") {
                            self.edge(target.original(node)?, vertices, edges, budget)?;
                        }
                    }
                }
            }
            if found {
                return Ok(());
            }
            at = self.imports[index];
        }
        Err(Error::Reference {
            offset: node.offset,
            reason: "CDC name is absent from the exact import scope",
        })
    }

    fn edge(
        &self,
        target: Location,
        vertices: &[Vertex],
        edges: &mut Vec<usize>,
        budget: &mut Budget<'_>,
    ) -> Result<(), Error> {
        budget.spend(vertices.len().max(1).ilog2() as usize + 1)?;
        let target = vertices
            .binary_search_by_key(&target, |vertex| vertex.location)
            .map_err(|_| Error::Reference {
                offset: self.original(target.namespace).nodes[target.node].offset,
                reason: "recursive definition category has no graph owner",
            })?;
        budget.push(edges, target)
    }

    fn validate_cycles(
        &self,
        vertices: &[Vertex],
        edges: &[usize],
        budget: &mut Budget<'_>,
    ) -> Result<(), Error> {
        let mut colors = Vec::new();
        budget.reserve(&mut colors, vertices.len())?;
        colors.resize(vertices.len(), 0_u8);
        let mut heights = Vec::new();
        budget.reserve(&mut heights, vertices.len())?;
        heights.resize(vertices.len(), 0_usize);
        let mut stack = Vec::new();
        budget.reserve(&mut stack, vertices.len().min(budget.limits.max_depth))?;
        for start in 0..vertices.len() {
            budget.spend(1)?;
            if colors[start] != 0 {
                continue;
            }
            colors[start] = 1;
            stack.push(Frame {
                vertex: start,
                next_edge: vertices[start].edges.start,
            });
            while let Some(frame) = stack.last_mut() {
                budget.spend(1)?;
                if frame.next_edge == vertices[frame.vertex].edges.end {
                    let mut height = 1;
                    for edge in vertices[frame.vertex].edges.clone() {
                        budget.spend(1)?;
                        height = height.max(heights[edges[edge]] + 1);
                    }
                    if height > budget.limits.max_depth {
                        return Err(Error::Capacity {
                            resource: "definition path depth",
                            limit: budget.limits.max_depth,
                        });
                    }
                    heights[frame.vertex] = height;
                    colors[frame.vertex] = 2;
                    stack.pop();
                    continue;
                }
                let target = edges[frame.next_edge];
                frame.next_edge += 1;
                let location = vertices[target].location;
                if colors[target] == 1 {
                    return Err(Error::Reference {
                        offset: self.original(location.namespace).nodes[location.node].offset,
                        reason: "recursive enumeration, constructed type, CDC or LN inheritance",
                    });
                }
                if colors[target] == 0 {
                    if stack.len() >= budget.limits.max_depth {
                        return Err(Error::Capacity {
                            resource: "definition path depth",
                            limit: budget.limits.max_depth,
                        });
                    }
                    colors[target] = 1;
                    stack.push(Frame {
                        vertex: target,
                        next_edge: vertices[target].edges.start,
                    });
                }
            }
        }
        Ok(())
    }
}
