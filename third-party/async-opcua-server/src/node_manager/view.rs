use super::metadata::{ExternalReferenceRequest, NodeMetadata};
use super::reference_queue::ReferenceQueue;
use ng_gateway_runtime::admission::ByteBudget;
use opcua_types::{
    admission::{
        buffer::StagedVec, cloning::AdmittedClone, shared::SharedDecoded, DecodeScope, Decoded,
    },
    EncodingResult, Error,
};
use std::hash::BuildHasher;
use std::sync::Arc;

use crate::session::{
    continuation_points::{ContinuationPoint, EmptyContinuationPoint},
    instance::Session,
};
use opcua_crypto::random;
use opcua_nodes::ReferenceDirection;
use opcua_nodes::TypeTree;
use opcua_types::{
    BrowseDescription, BrowseDescriptionResultMask, BrowseDirection, BrowsePath, BrowseResult,
    BrowseResultMask, ByteString, ExpandedNodeId, LocalizedText, NodeClass, NodeClassMask, NodeId,
    QualifiedName, ReferenceDescription, RelativePathElement, StatusCode,
};
use tracing::warn;

use super::{NodeManager, RequestContext};

#[derive(Debug)]
/// A reference pointing to some node in a different node manager.
pub struct ExternalReference {
    target_id: ExpandedNodeId,
    reference_type_id: NodeId,
    direction: ReferenceDirection,
}

impl ExternalReference {
    /// Merge actual admitted target/type owners without copying their published backing.
    pub fn new(
        target_id: Decoded<ExpandedNodeId>,
        reference_type_id: Decoded<NodeId>,
        direction: ReferenceDirection,
    ) -> EncodingResult<Decoded<Self>> {
        if !ng_gateway_runtime::admission::ByteBudget::is_same_domain(
            target_id.allocation_budget(),
            reference_type_id.allocation_budget(),
        ) {
            return Err(StatusCode::BadInvalidArgument.into());
        }
        let scope = DecodeScope::new(target_id.allocation_budget());
        let value = Self {
            target_id: scope.adopt(target_id)?,
            reference_type_id: scope.adopt(reference_type_id)?,
            direction,
        };
        Ok(scope.finish(value))
    }
}

/// Container for a node being browsed and the result of the browse operation.
pub struct BrowseNode {
    description: SharedDecoded<BrowseDescription>,
    references: StagedVec<Decoded<ReferenceDescription>>,
    status_code: StatusCode,
    input_continuation_point: Option<ContinuationPoint>,
    next_continuation_point: Option<ContinuationPoint>,
    external_continuation: Option<ReferenceQueue>,
    max_references_per_node: usize,
    input_index: usize,
    pub(crate) start_node_manager: usize,
    external_references: StagedVec<Decoded<ExternalReference>>,
}

pub(crate) struct BrowseContinuationPoint {
    pub node_manager_index: usize,
    pub state: BrowseContinuationState,
    description: SharedDecoded<BrowseDescription>,
    pub(crate) max_references_per_node: usize,
    external_references: StagedVec<Decoded<ExternalReference>>,
}

pub(crate) enum BrowseContinuationState {
    Provider(ContinuationPoint),
    External(ReferenceQueue),
}

pub(crate) struct PreparedBrowseResult {
    pub result: Decoded<BrowseResult>,
    pub point: Option<BrowseContinuationPoint>,
    pub input_index: usize,
    pub retired_input: Option<ContinuationPoint>,
}

impl PreparedBrowseResult {
    pub(crate) fn register(
        self,
        session: &Arc<parking_lot::RwLock<Session>>,
        rollback: &mut crate::session::continuation_rollback::ContinuationRollback,
    ) -> EncodingResult<(Decoded<BrowseResult>, usize)> {
        let Self {
            mut result,
            point,
            input_index,
            retired_input,
        } = self;
        if let Some(point) = point {
            let inserted = {
                session
                    .write()
                    .browse_continuation_points
                    .insert(&result.continuation_point, point)
            };
            match inserted {
                Ok(()) => rollback.remember(
                    crate::session::continuation_rollback::ContinuationKind::Browse,
                    &result.continuation_point,
                )?,
                Err(rejected) => {
                    let status = rejected.status;
                    drop(rejected.value);
                    if status == StatusCode::BadInvalidArgument {
                        return Err(Error::new(
                            status,
                            "Prepared Browse continuation changed allocation domain",
                        ));
                    }
                    result = result.map(|mut result| {
                        result.status_code = StatusCode::BadNoContinuationPoints;
                        result.continuation_point = ByteString::null();
                        result
                    });
                }
            }
        }
        drop(retired_input);
        Ok((result, input_index))
    }
}

impl crate::session::continuation_points::ContinuationValue for BrowseContinuationPoint {
    fn is_admitted_by(&self, budget: &ByteBudget) -> bool {
        self.description.is_admitted_by(budget)
            && match &self.state {
                BrowseContinuationState::Provider(point) => {
                    ng_gateway_runtime::admission::ByteBudget::is_same_domain(
                        point.allocation_budget(),
                        budget,
                    )
                }
                BrowseContinuationState::External(queue) => {
                    ng_gateway_runtime::admission::ByteBudget::is_same_domain(
                        queue.allocation_budget(),
                        budget,
                    )
                }
            }
            && ng_gateway_runtime::admission::ByteBudget::is_same_domain(
                self.external_references.allocation_budget(),
                budget,
            )
    }
}

impl BrowseNode {
    pub(crate) fn new(
        description: Decoded<BrowseDescription>,
        max_references_per_node: usize,
        input_index: usize,
    ) -> EncodingResult<Self> {
        let budget = description.allocation_budget().clone();
        let description = SharedDecoded::from(description);
        Ok(Self {
            description,
            references: StagedVec::new(&DecodeScope::new(&budget), max_references_per_node)?,
            status_code: StatusCode::BadNodeIdUnknown,
            input_continuation_point: None,
            next_continuation_point: None,
            external_continuation: None,
            max_references_per_node,
            input_index,
            start_node_manager: 0,
            external_references: StagedVec::new(&DecodeScope::new(&budget), usize::MAX)?,
        })
    }

    pub(crate) fn from_continuation_point(
        point: BrowseContinuationPoint,
        input_index: usize,
    ) -> EncodingResult<Self> {
        let references = StagedVec::new(
            &DecodeScope::new(point.description.allocation_budget()),
            point.max_references_per_node,
        )?;
        let (input_continuation_point, external_continuation) = match point.state {
            BrowseContinuationState::Provider(point) => (Some(point), None),
            BrowseContinuationState::External(queue) => (None, Some(queue)),
        };
        Ok(Self {
            description: point.description,
            references,
            status_code: StatusCode::BadNodeIdUnknown,
            input_continuation_point,
            next_continuation_point: None,
            external_continuation,
            max_references_per_node: point.max_references_per_node,
            input_index,
            start_node_manager: point.node_manager_index,
            external_references: point.external_references,
        })
    }

    /// Borrow the original domain for actual provider factories and retained output fields.
    pub fn allocation_budget(&self) -> &ByteBudget {
        self.description.allocation_budget()
    }

    /// Set the response status for this requested node.
    pub fn set_status(&mut self, status_code: StatusCode) {
        self.status_code = status_code;
    }

    /// Borrow the typed current provider state while its original owner remains live.
    pub fn continuation_point<T: Send + Sync + 'static>(&self) -> Option<&T> {
        self.input_continuation_point
            .as_ref()
            .and_then(ContinuationPoint::get)
    }

    /// Transfer the actual typed provider state without detaching its backing credit.
    pub fn take_continuation_point<T: Send + Sync + 'static>(&mut self) -> Option<Decoded<T>> {
        self.input_continuation_point.as_ref()?.get::<T>()?;
        match self.input_continuation_point.take()?.take::<T>() {
            Ok(value) => Some(value),
            Err(point) => {
                self.input_continuation_point = Some(point);
                None
            }
        }
    }

    /// Admit the concrete provider box before retaining state for a later request.
    pub fn set_next_continuation_point<T: Send + Sync + 'static>(
        &mut self,
        point: Decoded<T>,
    ) -> EncodingResult<()> {
        if !ng_gateway_runtime::admission::ByteBudget::is_same_domain(
            point.allocation_budget(),
            self.allocation_budget(),
        ) {
            return Err(Error::new(
                StatusCode::BadInvalidArgument,
                "Browse continuation belongs to another original domain",
            ));
        }
        self.next_continuation_point = Some(ContinuationPoint::try_from(point)?);
        Ok(())
    }

    /// Number of accepted references retained by this response.
    pub fn result_len(&self) -> usize {
        self.references.as_slice().len()
    }

    /// Remaining references in this requested page.
    pub fn remaining(&self) -> usize {
        self.max_references_per_node
            .saturating_sub(self.result_len())
    }

    /// Retain an already filtered reference in its original domain.
    pub fn add_unchecked(
        &mut self,
        reference: Decoded<ReferenceDescription>,
    ) -> EncodingResult<()> {
        if !ng_gateway_runtime::admission::ByteBudget::is_same_domain(
            reference.allocation_budget(),
            self.allocation_budget(),
        ) {
            return Err(Error::new(
                StatusCode::BadInvalidArgument,
                "Browse response reference belongs to another original domain",
            ));
        }
        self.references.push_with(|| Ok(reference))
    }

    /// Whether the requested reference type includes this concrete source type.
    pub fn allows_reference_type(&self, ty: &NodeId, type_tree: &dyn TypeTree) -> bool {
        let reference_type = &self.description.reference_type_id;
        if reference_type.is_null() {
            return true;
        }
        if !matches!(
            type_tree.get(reference_type),
            Some(NodeClass::ReferenceType)
        ) {
            return false;
        }
        if self.description.include_subtypes {
            type_tree.is_subtype_of(ty, reference_type)
        } else {
            ty == reference_type
        }
    }

    /// Whether this requested class mask includes the source class.
    pub fn allows_node_class(&self, node_class: NodeClass) -> bool {
        let mask = NodeClassMask::from_bits_truncate(self.description.node_class_mask);
        mask.is_empty() || mask.contains(NodeClassMask::from_bits_truncate(node_class as u32))
    }

    /// Whether forward references are requested.
    pub fn allows_forward(&self) -> bool {
        matches!(
            self.description.browse_direction,
            BrowseDirection::Forward | BrowseDirection::Both
        )
    }

    /// Whether inverse references are requested.
    pub fn allows_inverse(&self) -> bool {
        matches!(
            self.description.browse_direction,
            BrowseDirection::Inverse | BrowseDirection::Both
        )
    }

    /// Validate reference direction, type and class before retaining a response row.
    pub fn matches_filter(
        &self,
        type_tree: &dyn TypeTree,
        reference: &ReferenceDescription,
    ) -> bool {
        if reference.node_id.is_null() {
            warn!("Skipping reference with null NodeId");
            return false;
        }
        if matches!(reference.node_class, NodeClass::Unspecified) {
            warn!(
                "Skipping reference {} with unspecified node class and NodeId",
                reference.node_id
            );
            return false;
        }
        if !reference.reference_type_id.is_null()
            && !matches!(
                type_tree.get(&reference.reference_type_id),
                Some(NodeClass::ReferenceType)
            )
        {
            warn!(
                "Skipping reference {} with invalid reference type",
                reference.node_id
            );
            return false;
        }
        self.allows_node_class(reference.node_class)
            && self.allows_reference_type(&reference.reference_type_id, type_tree)
    }

    /// Admit a newly constructed source description before copying it into the response or backlog.
    pub fn add(
        &mut self,
        type_tree: &dyn TypeTree,
        reference: Decoded<ReferenceDescription>,
    ) -> EncodingResult<Option<Decoded<ReferenceDescription>>> {
        if !self.matches_filter(type_tree, &reference) {
            return Ok(None);
        }
        if !ng_gateway_runtime::admission::ByteBudget::is_same_domain(
            reference.allocation_budget(),
            self.allocation_budget(),
        ) {
            return Err(Error::new(
                StatusCode::BadInvalidArgument,
                "Browse source reference changed allocation domain",
            ));
        }
        let mask = self.result_mask();
        let value = reference.map(|mut value| {
            if !mask.contains(BrowseDescriptionResultMask::RESULT_MASK_BROWSE_NAME) {
                value.browse_name = QualifiedName::null();
            }
            if !mask.contains(BrowseDescriptionResultMask::RESULT_MASK_DISPLAY_NAME) {
                value.display_name = LocalizedText::null();
            }
            if !mask.contains(BrowseDescriptionResultMask::RESULT_MASK_NODE_CLASS) {
                value.node_class = NodeClass::Unspecified;
            }
            if !mask.contains(BrowseDescriptionResultMask::RESULT_MASK_REFERENCE_TYPE) {
                value.reference_type_id = NodeId::null();
            }
            if !mask.contains(BrowseDescriptionResultMask::RESULT_MASK_TYPE_DEFINITION) {
                value.type_definition = ExpandedNodeId::null();
            }
            value
        });
        if self.remaining() > 0 {
            self.add_unchecked(value)?;
            Ok(None)
        } else {
            Ok(Some(value))
        }
    }

    /// Whether subtypes of the requested reference type are included.
    pub fn include_subtypes(&self) -> bool {
        self.description.include_subtypes
    }
    /// Observe the real immutable input owner without copying its variable fields.
    pub fn description(&self) -> &SharedDecoded<BrowseDescription> {
        &self.description
    }
    /// Requested node identity retained by its original immutable description.
    pub fn node_id(&self) -> &NodeId {
        &self.description.node_id
    }
    /// Requested reference direction.
    pub fn browse_direction(&self) -> BrowseDirection {
        self.description.browse_direction
    }
    /// Requested class mask.
    pub fn node_class_mask(&self) -> NodeClassMask {
        NodeClassMask::from_bits_truncate(self.description.node_class_mask)
    }
    /// Requested reference-description result fields.
    pub fn result_mask(&self) -> BrowseDescriptionResultMask {
        BrowseDescriptionResultMask::from_bits_truncate(self.description.result_mask)
    }
    /// Requested reference type, borrowed from its actual immutable owner.
    pub fn reference_type_id(&self) -> &NodeId {
        &self.description.reference_type_id
    }

    /// Prepare every retained field and output allocation before acquiring the Session registry lock.
    pub(crate) fn prepare_result(
        self,
        node_manager_index: usize,
        node_manager_count: usize,
    ) -> EncodingResult<PreparedBrowseResult> {
        let budget = self.allocation_budget().clone();
        let scope = DecodeScope::new(&budget);
        let mut references =
            scope.vector::<ReferenceDescription>(self.references.as_slice().len())?;
        for value in self.references {
            references.push(scope.adopt(value)?);
        }
        let next = match self.next_continuation_point {
            Some(point) => Some((BrowseContinuationState::Provider(point), node_manager_index)),
            None if self
                .external_continuation
                .as_ref()
                .is_some_and(|queue| !queue.is_empty()) =>
            {
                self.external_continuation
                    .map(|queue| (BrowseContinuationState::External(queue), usize::MAX))
            }
            None if node_manager_index + 1 < node_manager_count => {
                let marker = DecodeScope::new(&budget).finish(EmptyContinuationPoint);
                Some((
                    BrowseContinuationState::Provider(ContinuationPoint::try_from(marker)?),
                    node_manager_index + 1,
                ))
            }
            None => None,
        };
        let mut id = ByteString::null();
        let point = match next {
            Some((point, index)) => {
                let mut bytes = scope.vector::<u8>(6)?;
                bytes.resize(6, 0);
                random::bytes(&mut bytes);
                id = ByteString::from(bytes);
                Some(BrowseContinuationPoint {
                    node_manager_index: index,
                    state: point,
                    description: self.description,
                    max_references_per_node: self.max_references_per_node,
                    external_references: self.external_references,
                })
            }
            None => None,
        };
        Ok(PreparedBrowseResult {
            result: scope.finish(BrowseResult {
                status_code: self.status_code,
                continuation_point: id,
                references: Some(references),
            }),
            point,
            input_index: self.input_index,
            retired_input: self.input_continuation_point,
        })
    }

    /// Whether this manager completed the requested page.
    pub fn is_completed(&self) -> bool {
        self.remaining() == 0
            || self.next_continuation_point.is_some()
            || self.external_continuation.is_some()
    }

    pub(crate) fn drain_external_continuation(&mut self) -> EncodingResult<()> {
        let Some(mut queue) = self.external_continuation.take() else {
            return Ok(());
        };
        while self.remaining() > 0 {
            let Some(value) = queue.pop_front() else {
                break;
            };
            self.add_unchecked(value)?;
        }
        if !queue.is_empty() {
            self.external_continuation = Some(queue);
        }
        Ok(())
    }

    /// Admit the real slot before calling a provider factory, then retain only original-domain output.
    pub fn push_external_reference(
        &mut self,
        build: impl FnOnce(DecodeScope) -> EncodingResult<Decoded<ExternalReference>>,
    ) -> EncodingResult<()> {
        let budget = self.allocation_budget().clone();
        self.external_references.push_with(|| {
            let value = build(DecodeScope::new(&budget))?;
            if !ng_gateway_runtime::admission::ByteBudget::is_same_domain(
                value.allocation_budget(),
                &budget,
            ) {
                return Err(StatusCode::BadInvalidArgument.into());
            }
            Ok(value)
        })
    }

    /// Referenced target identities without detaching external-reference owners.
    pub fn get_external_refs(&self) -> impl Iterator<Item = &NodeId> {
        self.external_references
            .as_slice()
            .iter()
            .map(|value| &value.target_id.node_id)
    }

    /// Whether any external references remain unresolved.
    pub fn any_external_refs(&self) -> bool {
        !self.external_references.as_slice().is_empty()
    }

    pub(crate) fn resolve_external_references<'a>(
        &mut self,
        type_tree: &dyn TypeTree,
        resolve: impl Fn(&NodeId) -> Option<&'a NodeMetadata>,
    ) -> EncodingResult<()> {
        let budget = self.allocation_budget().clone();
        let mut queue = ReferenceQueue::new(&budget)?;
        let empty = StagedVec::new(&DecodeScope::new(&budget), usize::MAX)?;
        for reference in std::mem::replace(&mut self.external_references, empty) {
            if let Some(meta) = resolve(&reference.target_id.node_id) {
                let scope = DecodeScope::new(&budget);
                let candidate = ReferenceDescription {
                    reference_type_id: reference.reference_type_id.try_clone(&scope)?,
                    is_forward: matches!(reference.direction, ReferenceDirection::Forward),
                    node_id: reference.target_id.try_clone(&scope)?,
                    browse_name: meta.browse_name.try_clone(&scope)?,
                    display_name: meta.display_name.try_clone(&scope)?,
                    node_class: meta.node_class,
                    type_definition: meta.type_definition.try_clone(&scope)?,
                };
                let candidate = scope.finish(candidate);
                if let Some(value) = self.add(type_tree, candidate)? {
                    queue.push(value)?;
                }
            }
        }
        if !queue.is_empty() {
            self.external_continuation = Some(queue);
        }
        Ok(())
    }
}

#[derive(Debug)]
pub(crate) struct BrowsePathResultElement {
    pub(crate) node: Decoded<NodeId>,
    pub(crate) depth: usize,
    pub(crate) unmatched_browse_name: Option<Decoded<QualifiedName>>,
}

/// Active paths borrow the original request and own every newly constructed runtime field.
#[derive(Debug)]
pub struct BrowsePathItem<'a> {
    pub(crate) node: Decoded<NodeId>,
    input_index: usize,
    depth: usize,
    node_manager_index: usize,
    iteration_number: usize,
    path: &'a [RelativePathElement],
    results: StagedVec<BrowsePathResultElement>,
    status: StatusCode,
    unmatched_browse_name: Option<Decoded<QualifiedName>>,
    work_limit: usize,
}

impl<'a> BrowsePathItem<'a> {
    pub(crate) fn new(
        element: BrowsePathResultElement,
        input_index: usize,
        path: &'a BrowsePath,
        node_manager_index: usize,
        iteration_number: usize,
        work_limit: usize,
    ) -> EncodingResult<Self> {
        let elements = path.relative_path.elements.as_deref().unwrap_or_default();
        if element.depth > elements.len() {
            return Err(Error::new(
                StatusCode::BadInternalError,
                "Browse producer exceeded input depth",
            ));
        }
        let results = StagedVec::new(
            &DecodeScope::new(element.node.allocation_budget()),
            work_limit,
        )?;
        Ok(Self {
            node: element.node,
            input_index,
            depth: element.depth,
            node_manager_index,
            path: &elements[element.depth..],
            results,
            status: StatusCode::Good,
            iteration_number,
            unmatched_browse_name: element.unmatched_browse_name,
            work_limit,
        })
    }
    pub(crate) fn new_root(
        path: &'a BrowsePath,
        input_index: usize,
        budget: &ByteBudget,
        work_limit: usize,
    ) -> EncodingResult<Self> {
        let elements = path.relative_path.elements.as_deref().unwrap_or_default();
        let status = if elements.is_empty() {
            StatusCode::BadNothingToDo
        } else if elements.iter().any(|element| element.target_name.is_null()) {
            StatusCode::BadBrowseNameInvalid
        } else {
            StatusCode::Good
        };
        let node = Decoded::cloned(&path.starting_node, DecodeScope::new(budget))?;
        Ok(Self {
            node,
            input_index,
            depth: 0,
            node_manager_index: usize::MAX,
            path: elements,
            results: StagedVec::new(&DecodeScope::new(budget), work_limit)?,
            status,
            iteration_number: 0,
            unmatched_browse_name: None,
            work_limit,
        })
    }
    /// Remaining relative path borrowed from the original request.
    pub fn path(&self) -> &'a [RelativePathElement] {
        self.path
    }
    /// Current node retained by the original allocation domain.
    pub fn node_id(&self) -> &NodeId {
        self.node.as_ref()
    }
    /// Admit result slots and actual new node/name backing before invoking copy factories.
    pub fn add_element(
        &mut self,
        node: &NodeId,
        relative_depth: usize,
        name: Option<&QualifiedName>,
    ) -> EncodingResult<()> {
        if relative_depth > self.path.len() {
            return Err(Error::new(
                StatusCode::BadInternalError,
                "Browse result exceeds remaining path",
            ));
        }
        let depth = self.depth.checked_add(relative_depth).ok_or_else(|| {
            Error::new(
                StatusCode::BadEncodingLimitsExceeded,
                "Browse depth overflow",
            )
        })?;
        let budget = self.node.allocation_budget().clone();
        self.results.push_with(|| {
            Ok(BrowsePathResultElement {
                node: Decoded::cloned(node, DecodeScope::new(&budget))?,
                depth,
                unmatched_browse_name: name
                    .map(|name| Decoded::cloned(name, DecodeScope::new(&budget)))
                    .transpose()?,
            })
        })
    }
    /// Set the result status for this path branch.
    pub fn set_status(&mut self, status: StatusCode) {
        self.status = status;
    }
    pub(crate) fn take_results(&mut self) -> EncodingResult<StagedVec<BrowsePathResultElement>> {
        let empty = StagedVec::new(
            &DecodeScope::new(self.node.allocation_budget()),
            self.work_limit,
        )?;
        Ok(std::mem::replace(&mut self.results, empty))
    }
    pub(crate) fn input_index(&self) -> usize {
        self.input_index
    }
    pub(crate) fn node_manager_index(&self) -> usize {
        self.node_manager_index
    }
    /// Result status for this path branch.
    pub fn status(&self) -> StatusCode {
        self.status
    }
    /// Number of cross-manager iterations completed by this branch.
    pub fn iteration_number(&self) -> usize {
        self.iteration_number
    }
    /// Name still requiring validation by the manager owning the current node.
    pub fn unmatched_browse_name(&self) -> Option<&QualifiedName> {
        self.unmatched_browse_name.as_deref()
    }
    /// Mark the current node name as matched by its owning manager.
    pub fn set_browse_name_matched(&mut self, index: usize) {
        self.unmatched_browse_name = None;
        self.node_manager_index = index;
    }
}

#[derive(Debug)]
/// Container for a single node in a `RegisterNodes` call.
pub struct RegisterNodeItem {
    node_id: NodeId,
    registered: bool,
}

impl RegisterNodeItem {
    pub(crate) fn new(node_id: NodeId) -> Self {
        Self {
            node_id,
            registered: false,
        }
    }

    /// Node ID to register.
    pub fn node_id(&self) -> &NodeId {
        &self.node_id
    }

    /// Set the node registered status. This is returned to the client.
    pub fn set_registered(&mut self, registered: bool) {
        self.registered = registered;
    }

    pub(crate) fn into_result(self) -> Option<NodeId> {
        if self.registered {
            Some(self.node_id)
        } else {
            None
        }
    }
}

/// Implementation of translate_browse_path implemented by repeatedly calling browse.
/// Note that this is always less efficient than a dedicated implementation, but
/// for simple node managers it may be a simple solution to get translate browse paths support
/// without a complex implementation.
///
/// Arguments are simply the inputs to translate_browse_paths on `NodeManager`.
pub async fn impl_translate_browse_paths_using_browse(
    mgr: &(impl NodeManager + Send + Sync + 'static),
    context: &RequestContext,
    nodes: &mut [&mut BrowsePathItem<'_>],
) -> Result<(), StatusCode> {
    if context
        .operation_deadline
        .is_some_and(|deadline| std::time::Instant::now() >= deadline)
    {
        return Err(StatusCode::BadTimeout);
    }
    let budget = context.namespaces.allocation_budget().clone();
    let count = nodes
        .iter()
        .filter(|node| node.unmatched_browse_name().is_some())
        .count();
    let mut metadata_requests = StagedVec::new(&DecodeScope::new(&budget), count)?;
    metadata_requests.reserve(count)?;
    for (index, node) in nodes.iter().enumerate() {
        if node.unmatched_browse_name().is_some() {
            metadata_requests.push_with(|| {
                Ok((
                    index,
                    ExternalReferenceRequest::new(
                        Decoded::cloned(node.node_id(), DecodeScope::new(&budget))?,
                        BrowseDescriptionResultMask::RESULT_MASK_BROWSE_NAME,
                    ),
                ))
            })?;
        }
    }
    if count != 0 {
        let mut inputs = metadata_requests
            .as_mut()
            .iter_mut()
            .map(|entry| &mut entry.1);
        mgr.resolve_external_references(context, &mut inputs)?
            .await?;
    }
    for (index, request) in metadata_requests {
        if let Some(metadata) = request.into_inner() {
            let node = &mut nodes[index];
            if node
                .unmatched_browse_name()
                .is_some_and(|name| metadata.browse_name == *name)
            {
                node.set_browse_name_matched(context.current_node_manager_index);
            }
        }
    }

    let hashes = std::collections::hash_map::RandomState::new();
    let mut current_targets =
        opcua_nodes::allocation::table::AdmittedTable::<(u64, Decoded<NodeId>, usize)>::new(
            &budget,
        );
    let mut next_targets =
        opcua_nodes::allocation::table::AdmittedTable::<(u64, Decoded<NodeId>, usize)>::new(
            &budget,
        );
    let mut work_limit = 0usize;
    for (index, item) in nodes.iter().enumerate() {
        work_limit = work_limit
            .checked_add(item.work_limit)
            .ok_or(StatusCode::BadEncodingLimitsExceeded)?;
        if item.unmatched_browse_name.is_some() {
            continue;
        }
        let hash = hashes.hash_one((item.node_id(), index));
        current_targets
            .insert_with(
                hash,
                |row| row.0,
                || {
                    Ok((
                        hash,
                        Decoded::cloned(item.node_id(), DecodeScope::new(&budget))?,
                        index,
                    ))
                },
            )
            .map_err(StatusCode::from)?;
    }
    let mut work = 0usize;
    let mut depth = 0usize;
    while !current_targets.is_empty() {
        if context
            .operation_deadline
            .is_some_and(|deadline| std::time::Instant::now() >= deadline)
        {
            return Err(StatusCode::BadTimeout);
        }
        let scope = DecodeScope::new(&budget);
        let mut targets =
            StagedVec::new(&scope, current_targets.len()).map_err(StatusCode::from)?;
        targets.reserve(current_targets.len())?;
        for row in current_targets.iter() {
            let node = &nodes[row.2];
            let Some(element) = node.path().get(depth) else {
                continue;
            };
            targets
                .push_with(|| {
                    let scope = DecodeScope::new(&budget);
                    let description = BrowseDescription {
                        node_id: row.1.as_ref().try_clone(&scope)?,
                        browse_direction: if element.is_inverse {
                            BrowseDirection::Inverse
                        } else {
                            BrowseDirection::Forward
                        },
                        reference_type_id: element.reference_type_id.try_clone(&scope)?,
                        include_subtypes: element.include_subtypes,
                        node_class_mask: NodeClassMask::all().bits(),
                        result_mask: BrowseResultMask::BrowseName as u32,
                    };
                    BrowseNode::new(
                        scope.finish(description),
                        context
                            .info
                            .config
                            .limits
                            .operational
                            .max_references_per_browse_node,
                        row.2,
                    )
                })
                .map_err(StatusCode::from)?;
        }
        mgr.browse(context, targets.as_mut()).await?;
        while !targets.as_slice().is_empty() {
            if context
                .operation_deadline
                .is_some_and(|deadline| std::time::Instant::now() >= deadline)
            {
                return Err(StatusCode::BadTimeout);
            }
            let target_count = targets.as_slice().len();
            let mut next = StagedVec::new(&DecodeScope::new(&budget), target_count)
                .map_err(StatusCode::from)?;
            next.reserve(target_count)?;
            for mut target in targets {
                work = work
                    .checked_add(1)
                    .ok_or(StatusCode::BadEncodingLimitsExceeded)?;
                if work > work_limit {
                    return Err(StatusCode::BadEncodingLimitsExceeded);
                }
                let original_index = target.input_index;
                let path_target = &mut nodes[original_index];
                let element = path_target
                    .path()
                    .get(depth)
                    .ok_or(StatusCode::BadInternalError)?;
                let empty =
                    StagedVec::new(&DecodeScope::new(&budget), target.max_references_per_node)
                        .map_err(StatusCode::from)?;
                for reference in std::mem::replace(&mut target.references, empty) {
                    work = work
                        .checked_add(1)
                        .ok_or(StatusCode::BadEncodingLimitsExceeded)?;
                    if work > work_limit {
                        return Err(StatusCode::BadEncodingLimitsExceeded);
                    }
                    if reference.browse_name == element.target_name {
                        if path_target.path.len() > depth + 1 {
                            let id = &reference.node_id.node_id;
                            let hash = hashes.hash_one((id, original_index));
                            if next_targets
                                .find(hash, |row| row.2 == original_index && row.1.as_ref() == id)
                                .is_none()
                            {
                                next_targets
                                    .insert_with(
                                        hash,
                                        |row| row.0,
                                        || {
                                            Ok((
                                                hash,
                                                Decoded::cloned(id, DecodeScope::new(&budget))?,
                                                original_index,
                                            ))
                                        },
                                    )
                                    .map_err(StatusCode::from)?;
                            }
                        }
                        path_target
                            .add_element(&reference.node_id.node_id, depth + 1, None)
                            .map_err(StatusCode::from)?;
                    }
                }
                let empty = StagedVec::new(&DecodeScope::new(&budget), usize::MAX)
                    .map_err(StatusCode::from)?;
                for reference in std::mem::replace(&mut target.external_references, empty) {
                    path_target
                        .add_element(
                            &reference.target_id.node_id,
                            depth + 1,
                            Some(&element.target_name),
                        )
                        .map_err(StatusCode::from)?;
                }
                if target.next_continuation_point.is_some() {
                    target.input_continuation_point = target.next_continuation_point.take();
                    next.push_with(|| Ok(target)).map_err(StatusCode::from)?;
                }
            }
            if next.as_slice().is_empty() {
                break;
            }
            mgr.browse(context, next.as_mut()).await?;
            targets = next;
        }
        current_targets = next_targets;
        next_targets = opcua_nodes::allocation::table::AdmittedTable::new(&budget);
        depth = depth
            .checked_add(1)
            .ok_or(StatusCode::BadEncodingLimitsExceeded)?;
    }
    Ok(())
}
