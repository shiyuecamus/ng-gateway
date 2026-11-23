//! One original-session namespace interpretation and total deadline for discovery and installation.

use super::*;
use crate::{
    browser::{result::BrowserResult, BrowserPolicy},
    session::{process_service_result, process_unexpected_response},
    session_identity::SessionIdentity,
};
use ng_gateway_runtime::admission::ByteBudget;
use opcua_core::ResponseMessage;
use opcua_types::{
    namespaces::NamespaceMap, DataValue, ExpandedNodeId, ReadRequest, TimestampsToReturn,
};

/// Resolved local IDs either borrow the acquired graph or own an admitted namespace-adjusted copy.
pub(super) enum LocalNode<'a> {
    Borrowed(&'a NodeId),
    Owned(Decoded<NodeId>),
}
impl AsRef<NodeId> for LocalNode<'_> {
    fn as_ref(&self) -> &NodeId {
        match self {
            Self::Borrowed(id) => id,
            Self::Owned(id) => id.as_ref(),
        }
    }
}

/// The native origin remains coherent through every asynchronous model acquisition phase.
pub(super) struct Operation<'a> {
    pub(super) session: &'a Session,
    pub(super) identity: SessionIdentity,
    pub(super) namespaces: NamespaceMap,
    pub(super) budget: ByteBudget,
    pub(super) deadline: Instant,
    pub(super) token: &'a CancellationToken,
}
impl<'a> Operation<'a> {
    /// Discover namespace interpretation and reject replacement before any model work can proceed.
    pub(super) async fn start(
        session: &'a Session,
        deadline: Instant,
        token: &'a CancellationToken,
    ) -> Result<Self, Error> {
        let identity = session.server_session().ok_or_else(|| {
            Error::new(
                StatusCode::BadSessionIdInvalid,
                "Type discovery requires an active session",
            )
        })?;
        let budget = session
            .encoding_context()
            .read()
            .allocation_budget()
            .clone();
        let mut operation = Self {
            session,
            identity,
            namespaces: NamespaceMap::new(budget.clone()),
            budget,
            deadline,
            token,
        };
        operation.check()?;
        let scope = DecodeScope::new(&operation.budget);
        scope.reserve_array::<ReadValueId>(1)?;
        let mut nodes = Vec::new();
        nodes.try_reserve_exact(1).map_err(|_| {
            Error::new(
                StatusCode::BadOutOfMemory,
                "Namespace Read descriptor allocation failed",
            )
        })?;
        if nodes.capacity() != 1 {
            return Err(Error::new(
                StatusCode::BadInternalError,
                "Namespace Read descriptor differs from admission",
            ));
        }
        nodes.push(ReadValueId::from(NodeId::from(
            opcua_types::VariableId::ServerNamespaceArray,
        )));
        let reply = operation.read(scope.finish(nodes)).await?;
        if reply.len() != 1 {
            return Err(Error::new(
                StatusCode::BadDecodingError,
                "Namespace Read count is not one",
            ));
        }
        let value = &reply[0];
        let status = value.status.unwrap_or(StatusCode::Good);
        if !status.is_good() {
            return Err(Error::new(
                status,
                "Namespace Read does not have good status",
            ));
        }
        let Some(Variant::Array(values)) = &value.value else {
            return Err(Error::new(
                StatusCode::BadTypeMismatch,
                "NamespaceArray is not a String array",
            ));
        };
        let namespaces = NamespaceMap::from_array(values.as_ref(), &operation.budget)?;
        session
            .channel()
            .install_namespaces(&operation.identity, namespaces.clone(), deadline)?;
        operation.namespaces = namespaces;
        operation.check()?;
        Ok(operation)
    }

    /// Cancellation, original identity and total deadline are checked before and after each phase.
    pub(super) fn check(&self) -> Result<(), Error> {
        if self.token.is_cancelled() {
            return Err(Error::new(
                StatusCode::BadRequestCancelledByClient,
                "Type discovery cancelled",
            ));
        }
        self.session
            .channel()
            .ensure_model_until(&self.identity, Some(&self.namespaces), self.deadline)
            .map_err(|status| Error::new(status, "Type discovery origin or deadline retired"))
    }

    /// Resolve URI identity without allocating in the usual numeric-namespace case.
    pub(super) fn local<'b>(&self, id: &'b ExpandedNodeId) -> Result<LocalNode<'b>, Error> {
        if id.server_index != 0 {
            return Err(Error::new(
                StatusCode::BadNotSupported,
                "Remote type identity cannot be read on the source server",
            ));
        }
        if id.namespace_uri.as_ref().is_empty() {
            if !self.namespaces.contains_index(id.node_id.namespace) {
                return Err(Error::new(
                    StatusCode::BadNodeIdInvalid,
                    "Type namespace is absent from the captured map",
                ));
            }
            return Ok(LocalNode::Borrowed(&id.node_id));
        }
        let index = self
            .namespaces
            .get_index(id.namespace_uri.as_ref())
            .ok_or_else(|| {
                Error::new(
                    StatusCode::BadNodeIdInvalid,
                    "Type namespace URI is absent from the captured map",
                )
            })?;
        if index == id.node_id.namespace {
            return Ok(LocalNode::Borrowed(&id.node_id));
        }
        let scope = DecodeScope::new(&self.budget);
        let mut value = id.node_id.try_clone(&scope)?;
        value.namespace = index;
        Ok(LocalNode::Owned(scope.finish(value)))
    }

    /// Borrow names until a final type definition is constructed with its own native owner.
    pub(super) fn name(&self, name: &str) -> Result<Decoded<String>, Error> {
        let scope = DecodeScope::new(&self.budget);
        scope.reserve_array::<u8>(name.len())?;
        let mut value = String::new();
        value
            .try_reserve_exact(name.len())
            .map_err(|_| Error::new(StatusCode::BadOutOfMemory, "Type name allocation failed"))?;
        if value.capacity() != name.len() {
            return Err(Error::new(
                StatusCode::BadInternalError,
                "Type name differs from admission",
            ));
        }
        value.push_str(name);
        Ok(scope.finish(value))
    }

    /// Transfer admitted descriptors synchronously into the actual bound browser before releasing staging.
    pub(super) async fn browse<P: BrowserPolicy>(
        &self,
        initial: Decoded<Vec<BrowseDescription>>,
        policy: P,
        config: BrowserConfig,
    ) -> Result<BrowserResult, Error> {
        self.check()?;
        let browser = self
            .session
            .browser()
            .handler(policy)
            .config(config)
            .token(self.token.clone())
            .bind_identity(self.identity.clone());
        let mut collection = None;
        let retired = initial.map(|descriptions| {
            collection = Some(browser.run_into_result(descriptions, self.deadline));
        });
        drop(retired);
        let collection = collection.ok_or_else(|| {
            Error::new(
                StatusCode::BadInternalError,
                "Type browser was not prepared",
            )
        })?;
        // The original execution finishes cleanup even when collected graph admission fails.
        let result = collection.await?;
        self.check()?;
        Ok(result)
    }

    /// Prepare encoded native work under the original credential; temporary DTO copies retire before reply waiting.
    pub(super) async fn read(
        &self,
        nodes: Decoded<Vec<ReadValueId>>,
    ) -> Result<Decoded<Vec<DataValue>>, Error> {
        self.check()?;
        let header = self
            .session
            .channel()
            .make_session_header_until(&self.identity, self.deadline)
            .map_err(|status| Error::new(status, "Type Read origin retired"))?;
        let mut prepared = None;
        let retired = nodes.map(|nodes| {
            prepared = Some(self.session.channel().prepare_until(
                ReadRequest {
                    request_header: header,
                    max_age: 0.0,
                    timestamps_to_return: TimestampsToReturn::Neither,
                    nodes_to_read: Some(nodes),
                },
                self.deadline,
            ));
        });
        let preparation = prepared.ok_or_else(|| {
            Error::new(StatusCode::BadInternalError, "Type Read was not prepared")
        })?;
        let request = tokio::select! {biased;
            _=self.token.cancelled()=>return Err(Error::new(StatusCode::BadRequestCancelledByClient,"Type Read preparation cancelled")),
            request=preparation=>request?,
        };
        drop(retired);
        self.check()?;
        let response = tokio::select! {biased;
            _=self.token.cancelled()=>return Err(Error::new(StatusCode::BadRequestCancelledByClient,"Type Read cancelled")),
            response=request.send()=>response?,
        };
        self.check()?;
        response
            .try_map(|response| match response {
                ResponseMessage::Read(response) => {
                    process_service_result(&response.response_header)?;
                    response.results.ok_or(StatusCode::BadDecodingError)
                }
                response => Err(process_unexpected_response(&response)),
            })
            .map_err(|status| Error::new(status, "Type Read response rejected"))
    }
}
