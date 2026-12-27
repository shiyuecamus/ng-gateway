//! Bounded local projections of OPC UA metadata shared by isolated discovery
//! and a targeted preflight of an already approved Method.

pub(crate) mod codec;
pub(crate) mod schema;
pub(crate) mod validation;
use crate::node_ref::OpcUaNodeRef;
use futures::{pin_mut, StreamExt};
use ng_gateway_models::{
    control::method::{Argument, Method},
    value::data_type::DataType,
};
use ng_gateway_sdk::error::{DriverError, DriverResult};
use opcua_client::{
    browser::{BrowseFilter, BrowseResultItem, NoneBrowserPolicy},
    services::Read,
    session_identity::SessionIdentity,
    RequestRetryPolicy, Session, UARequest,
};
use opcua_types::{
    admission::Decoded, argument::Argument as NativeArgument, array::values::Values,
    namespaces::NamespaceMap, AttributeId, BrowseDirection, DataTypeId, DataValue, ExpandedNodeId,
    NodeClass, NodeId, ReadResponse, ReadValueId, ReferenceDescription, ReferenceTypeId,
    StatusCode, TimestampsToReturn, Variant,
};
use std::{
    collections::HashSet,
    time::{Duration, Instant},
};
use tokio_util::sync::CancellationToken;

/// Method verification is fail-closed; it may not retry the browse on a new association.
#[derive(Clone, Copy)]
struct Once;
impl RequestRetryPolicy for Once {
    fn get_next_delay(&mut self, _: StatusCode) -> Option<Duration> {
        None
    }
}

fn invalid(reason: &'static str) -> DriverError {
    DriverError::ValidationError(reason.into())
}

pub(crate) fn scalar(node: &NodeId) -> Option<DataType> {
    if node.namespace != 0 {
        return None;
    }
    Some(match node.as_data_type_id().ok()? {
        DataTypeId::Boolean => DataType::Boolean,
        DataTypeId::SByte => DataType::Int8,
        DataTypeId::Byte => DataType::UInt8,
        DataTypeId::Int16 => DataType::Int16,
        DataTypeId::UInt16 => DataType::UInt16,
        DataTypeId::Int32 => DataType::Int32,
        DataTypeId::UInt32 => DataType::UInt32,
        DataTypeId::Int64 => DataType::Int64,
        DataTypeId::UInt64 => DataType::UInt64,
        DataTypeId::Float => DataType::Float32,
        DataTypeId::Double => DataType::Float64,
        DataTypeId::String => DataType::String,
        DataTypeId::ByteString => DataType::Binary,
        DataTypeId::DateTime => DataType::Timestamp,
        _ => return None,
    })
}

/// Bad or uncertain metadata is never silently interpreted as absence.
pub(crate) fn value(item: &DataValue) -> Option<&Variant> {
    item.status
        .unwrap_or(StatusCode::Good)
        .is_good()
        .then_some(item.value.as_ref())
        .flatten()
}

/// Original decoded responses own every variable-width payload borrowed by a projection.
pub(crate) struct Attributes(Vec<Decoded<ReadResponse>>);
impl Attributes {
    pub(crate) fn iter(&self) -> impl Iterator<Item = &DataValue> {
        self.0
            .iter()
            .flat_map(|reply| reply.results.as_deref().unwrap_or_default())
    }
}

pub(crate) struct References(Vec<Decoded<Vec<BrowseResultItem>>>);
impl References {
    pub(crate) fn iter(&self) -> impl Iterator<Item = &ReferenceDescription> {
        self.0
            .iter()
            .flat_map(|batch| batch.iter())
            .flat_map(BrowseResultItem::references)
    }
}

/// Every operation reuses this exact server identity, namespace table and deadline.
pub(crate) struct Model<'a> {
    session: &'a Session,
    identity: SessionIdentity,
    namespaces: NamespaceMap,
    deadline: Instant,
    cancel: CancellationToken,
    remaining: u32,
    max_read: usize,
    max_references: u32,
    pub(crate) schema: Option<schema::Schema>,
}

impl<'a> Model<'a> {
    pub(crate) fn new(
        session: &'a Session,
        deadline: Instant,
        cancel: CancellationToken,
        remaining: u32,
        max_read: usize,
        max_references: u32,
    ) -> DriverResult<Self> {
        let identity = session
            .server_session()
            .ok_or(DriverError::ServiceUnavailable)?;
        let namespaces = session.encoding_context().read().namespaces().clone();
        Ok(Self {
            session,
            identity,
            namespaces,
            deadline,
            cancel,
            remaining,
            max_read: max_read.max(1),
            max_references: max_references.max(1),
            schema: None,
        })
    }
    pub(crate) fn remaining(&self) -> u32 {
        self.remaining
    }
    fn consume(&mut self, units: usize) -> DriverResult<()> {
        if self.cancel.is_cancelled() {
            return Err(DriverError::ServiceUnavailable);
        }
        if Instant::now() >= self.deadline {
            return Err(DriverError::Timeout(Duration::ZERO));
        }
        self.remaining = self
            .remaining
            .checked_sub(u32::try_from(units).map_err(|_| DriverError::DataAdmission)?)
            .ok_or(DriverError::DataAdmission)?;
        Ok(())
    }
    pub(crate) fn resolve(&self, stable: &str) -> DriverResult<NodeId> {
        stable.parse::<OpcUaNodeRef>()?.resolve(&self.namespaces)
    }
    pub(crate) fn stable(&self, node: &NodeId) -> DriverResult<String> {
        let text = OpcUaNodeRef::try_from((node, &self.namespaces))?.to_string();
        if text.len() > 4096 {
            return Err(invalid("OPC UA node identity is too large"));
        }
        Ok(text)
    }
    pub(crate) fn local(&self, id: &ExpandedNodeId) -> Option<NodeId> {
        if id.server_index != 0 {
            return None;
        }
        self.namespaces.resolve_node_id(id).map(|n| n.into_owned())
    }
    /// A single original root, no recursive follow and no implicit wildcard fallback.
    pub(crate) async fn browse(
        &mut self,
        parent: &NodeId,
        filter: BrowseFilter,
    ) -> DriverResult<References> {
        self.consume(1)?;
        let stop = self.cancel.child_token();
        let source = self
            .session
            .browser()
            .handler(NoneBrowserPolicy)
            .retry_policy(Once)
            .bind_identity(self.identity.clone())
            .token(stop.clone())
            .max_nodes_per_request(1)
            .max_concurrent_requests(1)
            .max_references_per_node(self.max_references)
            .max_continuation_point_retries(0)
            .run(
                vec![filter.new_description_from_node(parent.clone())],
                self.deadline,
            );
        pin_mut!(source);
        let mut held = Vec::new();
        while let Some(batch) = source.next().await {
            let batch = batch.map_err(|e| {
                DriverError::ValidationError(format!("OPC UA Browse failed: {}", e.status()))
            })?;
            let checked = (|| {
                self.consume(1)?;
                for result in batch.iter() {
                    if !result.status().is_good() || result.parent_id() != parent {
                        return Err(invalid("OPC UA browse result was denied or unrelated"));
                    }
                    self.consume(result.references().len())?;
                }
                Ok(())
            })();
            if let Err(error) = checked {
                stop.cancel();
                while source.next().await.is_some() {}
                return Err(error);
            }
            held.push(batch);
        }
        self.consume(0)?;
        Ok(References(held))
    }

    /// Keep the server's operation limit distinct from the native byte limit.
    pub(crate) async fn read(&mut self, items: Vec<ReadValueId>) -> DriverResult<Attributes> {
        let mut held = Vec::new();
        for batch in items.chunks(self.max_read) {
            self.consume(batch.len())?;
            let read = Read::new(self.session)
                .nodes_to_read(batch.to_vec())
                .timestamps_to_return(TimestampsToReturn::Neither)
                .max_age(0.0)
                .deadline(self.deadline);
            let handle = read.header().request_handle;
            let reply = read.send(self.session.channel()).await.map_err(|e| {
                DriverError::ValidationError(format!("OPC UA metadata Read failed: {}", e.status()))
            })?;
            if reply.response_header.request_handle != handle
                || !reply.response_header.service_result.is_good()
                || reply.results.as_ref().map(Vec::len) != Some(batch.len())
            {
                return Err(invalid("OPC UA metadata result is not correlated"));
            }
            held.push(reply);
        }
        self.consume(0)?;
        Ok(Attributes(held))
    }

    /// Missing properties on a successfully read method mean zero arguments.
    /// A present property with an unreadable or malformed value is an error.
    fn arguments(
        &self,
        attribute: &DataValue,
        optional: &HashSet<String>,
    ) -> DriverResult<Vec<Argument>> {
        let Some(Variant::Array(array)) = value(attribute) else {
            return Err(invalid("method argument metadata is unreadable"));
        };
        let Values::ExtensionObject(values) = array.values() else {
            return Err(invalid("method arguments have the wrong encoding"));
        };
        if values.len() > 256 || array.dimensions().is_some() {
            return Err(invalid("invalid method argument array shape"));
        }
        let mut names = HashSet::new();
        let mut trailing = false;
        let mut arguments = Vec::with_capacity(values.len());
        for value in values {
            let arg = value
                .inner_as::<NativeArgument>()
                .ok_or_else(|| invalid("expected standard OPC UA Argument metadata"))?;
            let name = arg.name.as_ref();
            if name.is_empty()
                || name.len() > 256
                || name.chars().any(char::is_control)
                || !names.insert(name)
            {
                return Err(invalid("ambiguous method argument name"));
            }
            let is_optional = optional.contains(name);
            if trailing && !is_optional {
                return Err(invalid("only trailing arguments may be optional"));
            }
            trailing |= is_optional;
            let dimensions = arg.array_dimensions.clone().unwrap_or_default();
            if !(-3..=16).contains(&arg.value_rank)
                || arg.value_rank.max(0) as usize != dimensions.len()
            {
                return Err(invalid("method rank and dimensions disagree"));
            }
            arguments.push(Argument {
                name: name.into(),
                type_id: self.stable(&arg.data_type)?,
                data_type: scalar(&arg.data_type),
                value_rank: arg.value_rank,
                dimensions,
                optional: is_optional,
            });
        }
        if !optional.iter().all(|name| names.contains(name.as_str())) {
            return Err(invalid("unknown optional argument declaration"));
        }
        Ok(arguments)
    }

    /// Observe the dictionary and execution permissions. This never calls the method.
    pub(crate) async fn signature(
        &mut self,
        server: &str,
        object: &NodeId,
        method: &NodeId,
    ) -> DriverResult<(Method, bool)> {
        let properties = self
            .browse(
                method,
                BrowseFilter::new(BrowseDirection::Forward, ReferenceTypeId::HasProperty, true),
            )
            .await?;
        let optional = self
            .browse(
                method,
                BrowseFilter::new(
                    BrowseDirection::Forward,
                    ReferenceTypeId::HasOptionalInputArgumentDescription,
                    true,
                ),
            )
            .await?;
        let mut names = HashSet::new();
        let mut descriptions = std::collections::HashMap::new();
        for description in optional.iter() {
            if description.node_class != NodeClass::Variable
                || !names.insert(description.browse_name.name.as_ref().to_owned())
            {
                return Err(invalid("invalid optional input description"));
            }
            let node = self
                .local(&description.node_id)
                .ok_or_else(|| invalid("non-local optional argument description"))?;
            descriptions.insert(description.browse_name.name.as_ref().to_owned(), node);
        }
        let mut input = None;
        let mut output = None;
        for prop in properties.iter() {
            if prop.browse_name.namespace_index != 0 {
                continue;
            }
            let slot = match prop.browse_name.name.as_ref() {
                "InputArguments" => &mut input,
                "OutputArguments" => &mut output,
                _ => continue,
            };
            let target = self
                .local(&prop.node_id)
                .ok_or_else(|| invalid("argument property is not on this server"))?;
            if prop.node_class != NodeClass::Variable || slot.replace(target).is_some() {
                return Err(invalid("ambiguous method argument property"));
            }
        }
        let mut reads = vec![
            ReadValueId::new(method.clone(), AttributeId::Executable),
            ReadValueId::new(method.clone(), AttributeId::UserExecutable),
        ];
        reads.extend(
            input
                .iter()
                .chain(output.iter())
                .cloned()
                .map(ReadValueId::new_value),
        );
        let fields = self.read(reads).await?;
        let mut iter = fields.iter();
        let executable = matches!(iter.next().and_then(value), Some(Variant::Boolean(true)));
        let authorized = matches!(iter.next().and_then(value), Some(Variant::Boolean(true)));
        let mut parameters =
            |present: bool, optional: &HashSet<String>| -> DriverResult<Vec<Argument>> {
                if !present {
                    return Ok(Vec::new());
                }
                self.arguments(
                    iter.next()
                        .ok_or_else(|| invalid("missing argument values"))?,
                    optional,
                )
            };
        let mut inputs = parameters(input.is_some(), &names)?;
        let mut outputs = parameters(output.is_some(), &HashSet::new())?;
        if !names.is_empty() && inputs.is_empty() {
            return Err(invalid("input property unavailable"));
        }
        let (types, schema) = self.types(&mut inputs, &mut outputs).await?;
        self.schema = schema;
        let object_id = self.stable(object)?;
        let mut signature = Method {
            server_uri: server.to_owned(),
            declaration: object_id.clone(),
            object_id,
            method_id: self.stable(method)?,
            inputs,
            outputs,
            types,
            defaults: Vec::new(),
        };
        let mut reads = Vec::new();
        for input in signature.inputs.iter().filter(|a| a.optional) {
            let node = descriptions
                .remove(&input.name)
                .ok_or_else(|| invalid("missing optional argument description"))?;
            reads.push(ReadValueId::new_value(node));
        }
        if !reads.is_empty() {
            let response = self.read(reads).await?;
            let mut remaining = 65536;
            for (arg, reply) in signature
                .inputs
                .iter()
                .filter(|a| a.optional)
                .zip(response.iter())
            {
                let declared =
                    value(reply).ok_or_else(|| invalid("optional input default is unreadable"))?;
                let value = codec::output(
                    &signature.types,
                    self.schema.as_ref(),
                    arg,
                    declared,
                    remaining,
                )?;
                let encoded = serde_json::value::to_raw_value(&value)
                    .map_err(|_| DriverError::DataAdmission)?;
                remaining = remaining
                    .checked_sub(encoded.get().len())
                    .ok_or(DriverError::DataAdmission)?;
                signature
                    .defaults
                    .push(ng_gateway_models::control::method::DefaultInput {
                        name: arg.name.clone(),
                        value: encoded,
                    });
            }
        }
        validation::check(&signature)?;
        Ok((signature, executable && authorized))
    }
}

impl Model<'_> {
    /// The exact active identity used for all metadata and subsequent Call admission.
    pub(crate) fn identity(&self) -> &SessionIdentity {
        &self.identity
    }

    /// Only inspect the selected Method's owners and the declared object's ancestry.
    pub(crate) async fn verify(&mut self, approved: &Method) -> DriverResult<(NodeId, NodeId)> {
        let actual = self
            .session
            .channel()
            .endpoint_info()
            .endpoint
            .server
            .application_uri
            .as_ref();
        if actual != approved.server_uri {
            return Err(invalid("OPC UA server application identity changed"));
        }
        let object = self.resolve(&approved.object_id)?;
        let method = self.resolve(&approved.method_id)?;
        let declaration = self.resolve(&approved.declaration)?;
        let owners = self
            .browse(
                &method,
                BrowseFilter::new(
                    BrowseDirection::Inverse,
                    ReferenceTypeId::HasComponent,
                    true,
                ),
            )
            .await?;
        if !owners.iter().any(|entry| {
            !entry.is_forward
                && matches!(entry.node_class, NodeClass::Object | NodeClass::ObjectType)
                && self.local(&entry.node_id).as_ref() == Some(&declaration)
        }) {
            return Err(invalid(
                "the Method no longer belongs to its declared owner",
            ));
        }
        if object != declaration {
            let mut current = object.clone();
            let mut visited = HashSet::new();
            for depth in 0..32 {
                if !visited.insert(current.clone()) {
                    return Err(invalid("cyclic method type definition"));
                }
                let relation = if depth == 0 {
                    BrowseFilter::new(
                        BrowseDirection::Forward,
                        ReferenceTypeId::HasTypeDefinition,
                        false,
                    )
                } else {
                    BrowseFilter::new(BrowseDirection::Inverse, ReferenceTypeId::HasSubtype, false)
                };
                let parents = self.browse(&current, relation).await?;
                let mut parent = parents
                    .iter()
                    .filter(|entry| entry.node_class == NodeClass::ObjectType);
                let next = parent
                    .next()
                    .and_then(|r| self.local(&r.node_id))
                    .ok_or_else(|| invalid("the selected object does not inherit this Method"))?;
                if parent.next().is_some() {
                    return Err(invalid("ambiguous method declaration hierarchy"));
                }
                current = next;
                if current == declaration {
                    break;
                }
            }
            if current != declaration {
                return Err(invalid("method inheritance exceeds the bounded profile"));
            }
        }
        let (mut found, executable) = self.signature(actual, &object, &method).await?;
        found.declaration = self.stable(&declaration)?;
        if !executable {
            return Err(invalid(
                "the current user is not permitted to run this Method",
            ));
        }
        if &found != approved {
            if found.types != approved.types {
                return Err(invalid(
                    "OPC UA Method type definition or Default Binary identity changed",
                ));
            }
            if found.defaults != approved.defaults {
                return Err(invalid("OPC UA Method default values changed"));
            }
            for (direction, original, current) in [
                ("input", &approved.inputs, &found.inputs),
                ("output", &approved.outputs, &found.outputs),
            ] {
                if original.len() != current.len() {
                    return Err(DriverError::ValidationError(format!(
                        "OPC UA Method {direction} count changed"
                    )));
                }
                if let Some(index) = original
                    .iter()
                    .zip(current)
                    .position(|(old, new)| old != new)
                {
                    return Err(DriverError::ValidationError(format!(
                        "OPC UA Method {direction} {} declaration changed",
                        index + 1
                    )));
                }
            }
            return Err(invalid("OPC UA Method identity changed"));
        }
        Ok((object, method))
    }
}
