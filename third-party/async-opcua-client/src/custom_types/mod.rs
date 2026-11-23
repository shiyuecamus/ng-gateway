//! Original-session, deadline-bound acquisition of immutable admitted type metadata.

use crate::{
    browser::{result::BrowserResult, BrowseFilter, BrowserConfig, NoneBrowserPolicy},
    session_identity::SessionIdentity,
    Session,
};
use opcua_types::{
    admission::{DecodeScope, Decoded},
    custom::{
        DataTypeTree, DataTypeVariant, EncodingIds, EnumTypeInfo, ParentIds, StructTypeInfo,
        TypeInfo, TypeTreeBuilder,
    },
    AttributeId, BrowseDescription, BrowseDirection, BrowseResultMaskFlags, DataTypeDefinition,
    Error, NodeClass, NodeClassMask, NodeId, ObjectId, ReadValueId, ReferenceTypeId, StatusCode,
    Variant,
};
use operation::{LocalNode, Operation};
use std::time::Instant;
use tokio_util::sync::CancellationToken;

mod definition;
mod operation;

/// A discovered immutable model retains the native origin needed for safe installation.
pub struct TypeModel {
    /// Metadata remains independently admitted through every loader/value observer.
    tree: DataTypeTree,
    /// Exact original server identity; replacement sessions cannot receive this model.
    identity: SessionIdentity,
    /// Numeric namespace meaning is scoped to the source model acquisition.
    namespaces: opcua_types::namespaces::NamespaceMap,
    /// Acquisition and publication share one total deadline.
    deadline: Instant,
    /// Discovery completion does not revoke the caller's cancellation authority.
    token: CancellationToken,
}
impl TypeModel {
    /// Borrow the immutable schema for constructing values tied to this model.
    pub fn schema(&self) -> &DataTypeTree {
        &self.tree
    }

    /// Publish under the original session, namespace, deadline and cancellation authority.
    pub fn install(self, session: &Session) -> Result<(), Error> {
        session
            .channel()
            .install_type_model(
                &self.identity,
                &self.namespaces,
                self.tree,
                self.deadline,
                &self.token,
            )
            .map_err(|status| Error::new(status, "Discovered type model installation rejected"))
    }
}

/// Discover selected local types and all parent relations under one original namespace/session deadline.
///
/// The filter must include every concrete structure dependency. Built-in scalar types are resolved
/// directly; remote-server metadata is outside this local acquisition operation.
pub struct DataTypeTreeBuilder<T> {
    /// Application selection is evaluated exactly once per discovered local DataType.
    filter: T,
    /// Native pagination/concurrency bounds apply to both hierarchy and encoding acquisition.
    config: BrowserConfig,
    /// Cancelling drives original browser cleanup and never publishes a partial model.
    token: CancellationToken,
    /// Maximum actual values in a native Read; odd sizes and one-value requests are supported.
    values_per_read: usize,
}

/// One bounded window borrows graph names/IDs and independently retains only required definitions.
struct Row<'a> {
    id: LocalNode<'a>,
    name: &'a str,
    structured: bool,
    is_abstract: Option<bool>,
    definition: Option<DataTypeDefinition>,
}

impl<T: FnMut(&NodeId) -> bool> DataTypeTreeBuilder<T> {
    /// Configure one local type selection without creating native work.
    pub fn new(filter: T) -> Self {
        Self {
            filter,
            config: BrowserConfig::default(),
            token: CancellationToken::new(),
            values_per_read: 1000,
        }
    }
    /// Set cancellation for the whole multi-service operation.
    pub fn token(mut self, token: CancellationToken) -> Self {
        self.token = token;
        self
    }
    /// Set native hierarchy and encoding browse limits.
    pub fn config(mut self, config: BrowserConfig) -> Self {
        self.config = config;
        self
    }
    /// Set the maximum values in each actual Read request.
    pub fn values_per_read(mut self, count: usize) -> Self {
        self.values_per_read = count;
        self
    }

    /// Build an origin-bound model; caller installation validates the same native session again.
    pub async fn build(mut self, session: &Session, deadline: Instant) -> Result<TypeModel, Error> {
        if self.values_per_read == 0 {
            return Err(Error::new(
                StatusCode::BadOutOfRange,
                "Type Read batch size must be nonzero",
            ));
        }
        let operation = Operation::start(session, deadline, &self.token).await?;
        let policy = BrowseFilter::new_hierarchical()
            .node_class_mask(NodeClassMask::DATA_TYPE)
            .result_mask(
                BrowseResultMaskFlags::ReferenceTypeId
                    | BrowseResultMaskFlags::IsForward
                    | BrowseResultMaskFlags::NodeClass
                    | BrowseResultMaskFlags::BrowseName,
            );
        let description = policy.new_description_from_node(ObjectId::DataTypesFolder.into());
        let scope = DecodeScope::new(&operation.budget);
        scope.reserve_array::<BrowseDescription>(1)?;
        let graph = operation
            .browse(scope.finish(vec![description]), policy, self.config.clone())
            .await?;
        let mut parents = ParentIds::new(&operation.budget);
        for (source, metadata) in graph.nodes() {
            operation.check()?;
            if source.server_index != 0 || metadata.node_class != Some(NodeClass::DataType) {
                continue;
            }
            let parent = operation.local(source)?;
            for edge in graph
                .references(source, BrowseDirection::Forward)
                .map_err(|status| Error::new(status, "Type parent adjacency invalid"))?
            {
                if edge.reference_type != &NodeId::from(ReferenceTypeId::HasSubtype)
                    || edge.target.server_index != 0
                {
                    continue;
                }
                if graph
                    .node(edge.target)
                    .is_none_or(|target| target.node_class != Some(NodeClass::DataType))
                {
                    return Err(Error::new(
                        StatusCode::BadDecodingError,
                        "Subtype target is not a described DataType",
                    ));
                }
                let child = operation.local(edge.target)?;
                parents = parents.add_type(child.as_ref(), parent.as_ref())?;
            }
        }
        let mut builder = TypeTreeBuilder::new(parents);
        let mut nodes = graph.nodes();
        let capacity = self.values_per_read.min(graph.nodes().count());
        loop {
            operation.check()?;
            let rows_scope = DecodeScope::new(&operation.budget);
            rows_scope.reserve_array::<Row<'_>>(capacity)?;
            let mut rows = Vec::new();
            rows.try_reserve_exact(capacity).map_err(|_| {
                Error::new(StatusCode::BadOutOfMemory, "Type window allocation failed")
            })?;
            if rows.capacity() != capacity {
                return Err(Error::new(
                    StatusCode::BadInternalError,
                    "Type window differs from admission",
                ));
            }
            while rows.len() < capacity {
                let Some((id, metadata)) = nodes.next() else {
                    break;
                };
                operation.check()?;
                if id.server_index != 0 || metadata.node_class != Some(NodeClass::DataType) {
                    continue;
                }
                let id = operation.local(id)?;
                if !(self.filter)(id.as_ref()) {
                    continue;
                }
                let structured = match builder.parent_ids().get_data_type_variant(id.as_ref()) {
                    Some(DataTypeVariant::Structure) => true,
                    Some(DataTypeVariant::Enumeration) => false,
                    _ => continue,
                };
                // These abstract fundamental carriers have native codecs, not a concrete schema body.
                if matches!(
                    id.as_ref().as_data_type_id(),
                    Ok(opcua_types::DataTypeId::Structure | opcua_types::DataTypeId::Enumeration)
                ) {
                    continue;
                }
                let name = metadata.browse_name.as_ref().ok_or_else(|| {
                    Error::new(
                        StatusCode::BadDecodingError,
                        "DataType BrowseName was not returned",
                    )
                })?;
                if name.name.as_ref().is_empty() {
                    return Err(Error::new(
                        StatusCode::BadDecodingError,
                        "DataType BrowseName is empty",
                    ));
                }
                rows.push(Row {
                    id,
                    name: name.name.as_ref(),
                    structured,
                    is_abstract: None,
                    definition: None,
                });
            }
            if rows.is_empty() {
                break;
            }
            self.read_window(&operation, &mut rows).await?;
            let encodings = self.encodings(&operation, &rows).await?;
            for mut row in rows {
                operation.check()?;
                let abstract_type = row.is_abstract.ok_or_else(|| {
                    Error::new(
                        StatusCode::BadDecodingError,
                        "IsAbstract missing after Read",
                    )
                })?;
                let definition = row.definition.take().ok_or_else(|| {
                    Error::new(
                        StatusCode::BadDecodingError,
                        "Required type definition missing after Read",
                    )
                })?;
                let ids = self.encoding_ids(
                    &operation,
                    encodings.as_ref(),
                    row.id.as_ref(),
                    row.structured,
                    abstract_type,
                )?;
                if let DataTypeDefinition::Structure(definition) = &definition {
                    if !definition.default_encoding_id.is_null()
                        && (abstract_type
                            || ids
                                .as_ref()
                                .as_ref()
                                .is_none_or(|ids| ids.binary_id != definition.default_encoding_id))
                    {
                        return Err(Error::new(StatusCode::BadDecodingError,
                            "Declared DefaultEncodingId differs from the discovered Default Binary encoding"));
                    }
                }
                let metadata: TypeInfo = match definition {
                    DataTypeDefinition::Structure(definition) => {
                        let ids = ids
                            .try_map(|ids| ids.ok_or(StatusCode::BadDecodingError))
                            .map_err(|status| {
                                Error::new(status, "Structured type encoding IDs are missing")
                            })?;
                        StructTypeInfo::from_definition(
                            definition,
                            operation.name(row.name)?,
                            ids,
                            abstract_type,
                            row.id.as_ref(),
                            builder.parent_ids(),
                        )?
                        .into()
                    }
                    DataTypeDefinition::Enum(definition) => {
                        EnumTypeInfo::try_from(definition)?.into()
                    }
                };
                builder = builder.add_type(row.id.as_ref(), metadata)?;
            }
            drop(rows_scope);
        }
        operation.check()?;
        let tree = builder.finish()?;
        operation.check()?;
        Ok(TypeModel {
            tree,
            identity: operation.identity,
            namespaces: operation.namespaces,
            deadline,
            token: self.token,
        })
    }

    /// Request exact attributes in bounded batches and retain every required status and payload kind.
    async fn read_window(
        &self,
        operation: &Operation<'_>,
        rows: &mut [Row<'_>],
    ) -> Result<(), Error> {
        let count = rows.len().checked_mul(2).ok_or_else(|| {
            Error::new(
                StatusCode::BadEncodingLimitsExceeded,
                "Type attribute count overflow",
            )
        })?;
        for start in (0..count).step_by(self.values_per_read) {
            operation.check()?;
            let length = (count - start).min(self.values_per_read);
            let positions = start..start + length;
            let scope = DecodeScope::new(&operation.budget);
            scope.reserve_array::<ReadValueId>(length)?;
            let mut requests = Vec::new();
            requests.try_reserve_exact(length).map_err(|_| {
                Error::new(
                    StatusCode::BadOutOfMemory,
                    "Type Read descriptors allocation failed",
                )
            })?;
            if requests.capacity() != length {
                return Err(Error::new(
                    StatusCode::BadInternalError,
                    "Type Read descriptors differ from admission",
                ));
            }
            for position in positions.clone() {
                let attribute = if position % 2 == 0 {
                    AttributeId::IsAbstract
                } else {
                    AttributeId::DataTypeDefinition
                };
                requests.push(ReadValueId::new(
                    rows[position / 2].id.as_ref().try_clone(&scope)?,
                    attribute,
                ));
            }
            let reply = operation.read(scope.finish(requests)).await?;
            if reply.len() != length {
                return Err(Error::new(
                    StatusCode::BadDecodingError,
                    "Type Read result count differs from request",
                ));
            }
            for (index, position) in positions.enumerate() {
                let row = position / 2;
                let status = reply[index].status.unwrap_or(StatusCode::Good);
                if !status.is_good() {
                    return Err(Error::new(
                        status,
                        "Required type attribute did not have good status",
                    ));
                }
                if position % 2 == 0 {
                    let Some(Variant::Boolean(value)) = reply[index].value else {
                        return Err(Error::new(
                            StatusCode::BadTypeMismatch,
                            "IsAbstract is not Boolean",
                        ));
                    };
                    rows[row].is_abstract = Some(value);
                } else {
                    rows[row].definition =
                        Some(DataTypeDefinition::try_from(definition::DefinitionRead {
                            reply: &reply,
                            index,
                            structured: rows[row].structured,
                        })?);
                }
            }
        }
        Ok(())
    }

    /// Encode only this bounded window's structure descriptors under staging admission.
    async fn encodings(
        &self,
        operation: &Operation<'_>,
        rows: &[Row<'_>],
    ) -> Result<Option<BrowserResult>, Error> {
        let count = rows.iter().filter(|row| row.structured).count();
        if count == 0 {
            return Ok(None);
        }
        let scope = DecodeScope::new(&operation.budget);
        scope.reserve_array::<BrowseDescription>(count)?;
        let mut descriptions = Vec::new();
        descriptions.try_reserve_exact(count).map_err(|_| {
            Error::new(
                StatusCode::BadOutOfMemory,
                "Encoding descriptor allocation failed",
            )
        })?;
        if descriptions.capacity() != count {
            return Err(Error::new(
                StatusCode::BadInternalError,
                "Encoding descriptors differ from admission",
            ));
        }
        for row in rows.iter().filter(|row| row.structured) {
            descriptions.push(BrowseDescription {
                node_id: row.id.as_ref().try_clone(&scope)?,
                browse_direction: BrowseDirection::Forward,
                reference_type_id: ReferenceTypeId::HasEncoding.into(),
                include_subtypes: false,
                node_class_mask: NodeClassMask::OBJECT.bits(),
                result_mask: (BrowseResultMaskFlags::ReferenceTypeId
                    | BrowseResultMaskFlags::IsForward
                    | BrowseResultMaskFlags::BrowseName
                    | BrowseResultMaskFlags::NodeClass)
                    .bits(),
            });
        }
        operation
            .browse(
                scope.finish(descriptions),
                NoneBrowserPolicy,
                self.config.clone(),
            )
            .await
            .map(Some)
    }

    /// Qualified default names are unique, local and consistent before any encoding can be installed.
    fn encoding_ids(
        &self,
        operation: &Operation<'_>,
        graph: Option<&BrowserResult>,
        id: &NodeId,
        structured: bool,
        is_abstract: bool,
    ) -> Result<Decoded<Option<EncodingIds>>, Error> {
        let scope = DecodeScope::new(&operation.budget);
        if !structured {
            return Ok(scope.finish(None));
        }
        let graph = graph.ok_or_else(|| {
            Error::new(
                StatusCode::BadInternalError,
                "Required encoding graph missing",
            )
        })?;
        let mut ids = EncodingIds::default();
        for edge in graph
            .local_references(id, BrowseDirection::Forward)
            .map_err(|status| Error::new(status, "Encoding adjacency invalid"))?
        {
            if edge.reference_type != &NodeId::from(ReferenceTypeId::HasEncoding) {
                return Err(Error::new(
                    StatusCode::BadDecodingError,
                    "Encoding browse returned another reference type",
                ));
            }
            if is_abstract {
                return Err(Error::new(
                    StatusCode::BadDecodingError,
                    "Abstract DataType has a forbidden HasEncoding reference",
                ));
            }
            let description = graph.node(edge.target).ok_or_else(|| {
                Error::new(StatusCode::BadDecodingError, "Encoding metadata missing")
            })?;
            if description.node_class != Some(NodeClass::Object) {
                return Err(Error::new(
                    StatusCode::BadDecodingError,
                    "DataTypeEncoding target is not an Object",
                ));
            }
            let name = description.browse_name.as_ref().ok_or_else(|| {
                Error::new(StatusCode::BadDecodingError, "Encoding BrowseName missing")
            })?;
            if name.namespace_index != 0 {
                continue;
            }
            let slot = match name.name.as_ref() {
                "Default Binary" => &mut ids.binary_id,
                "Default XML" => &mut ids.xml_id,
                "Default JSON" => &mut ids.json_id,
                _ => continue,
            };
            if !slot.is_null() {
                return Err(Error::new(
                    StatusCode::BadDecodingError,
                    "Duplicate default encoding name",
                ));
            }
            let local = operation.local(edge.target)?;
            if local.as_ref().is_null() {
                return Err(Error::new(
                    StatusCode::BadDecodingError,
                    "Default encoding identity is null",
                ));
            }
            *slot = local.as_ref().try_clone(&scope)?;
        }
        Ok(scope.finish(Some(ids)))
    }
}

#[cfg(test)]
mod peer_tests;
