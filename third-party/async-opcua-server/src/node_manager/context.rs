use std::sync::Arc;

use crate::{
    authenticator::{AuthManager, UserToken},
    info::ServerInfo,
    session::instance::Session,
    SubscriptionCache,
};
use opcua_core::{sync::RwLock, trace_read_lock};
use opcua_nodes::TypeTree;
use opcua_types::{BrowseDescriptionResultMask, NodeId};
use parking_lot::lock_api::{RawRwLock, RwLockReadGuard};
use tracing::debug_span;
use tracing_futures::Instrument;

use super::{
    metadata::{ExternalReferenceRequest, NodeMetadata, OwnedMetadataInputs},
    DefaultTypeTree, NodeManagers,
};

/// Trait for providing a static reference to the type tree for a specific user.
/// This allows subscriptions to hold a reference to the type tree.
pub trait TypeTreeForUserStatic: Send + Sync {
    /// Get the type tree read context. This may lock.
    fn get_type_tree<'a>(&'a self) -> Box<dyn TypeTreeReadContext + 'a>;
}

impl<T> TypeTreeForUserStatic for RwLock<T>
where
    T: TypeTree + Send + Sync + 'static,
{
    fn get_type_tree<'a>(&'a self) -> Box<dyn TypeTreeReadContext + 'a> {
        Box::new(trace_read_lock!(self))
    }
}

/// Trait for providing a dynamic type tree for a user.
/// This is a bit complex, it doesn't return a type tree directly,
/// instead it returns something that wraps a type tree, for example
/// a `RwLockReadGuard<'_, RawRwLock, dyn TypeTree>`
pub trait TypeTreeForUser: Send + Sync {
    /// Get the type tree for the user associated with the given `ctx`.
    /// This can be the server global type tree, or a custom type tree for each individual user.
    ///
    /// It is sync, so you should do any setup in your [`AuthManager`] implementation.
    fn get_type_tree_for_user<'a>(
        &'a self,
        ctx: &'a RequestContext,
    ) -> Box<dyn TypeTreeReadContext + 'a>;

    /// Get a static reference to a type tree getter for the current user.
    /// This is used to allow subscriptions to hold a reference
    /// to the type tree for events.
    fn get_type_tree_static(&self, ctx: &RequestContext) -> Arc<dyn TypeTreeForUserStatic>;
}

pub(crate) struct DefaultTypeTreeGetter;

impl TypeTreeForUser for DefaultTypeTreeGetter {
    fn get_type_tree_for_user<'a>(
        &'a self,
        ctx: &'a RequestContext,
    ) -> Box<dyn TypeTreeReadContext + 'a> {
        Box::new(trace_read_lock!(ctx.type_tree))
    }

    fn get_type_tree_static(&self, ctx: &RequestContext) -> Arc<dyn TypeTreeForUserStatic> {
        ctx.type_tree.clone()
    }
}

/// Type returned from [`TypeTreeForUser`], a trait for something that dereferences
/// to a `dyn TypeTree`.
pub trait TypeTreeReadContext {
    /// Dereference to a dynamic [TypeTree].
    fn get(&self) -> &dyn TypeTree;
}

impl<R: RawRwLock, T: TypeTree> TypeTreeReadContext for RwLockReadGuard<'_, R, T> {
    fn get(&self) -> &dyn TypeTree {
        &**self
    }
}

/// Native request metadata is inline; cloning retains already admitted immutable owners.
/// Principal/session authority is immutable outside native request constructors.
#[derive(Clone)]
pub struct RequestContext {
    /// Index of the current native node manager.
    pub current_node_manager_index: usize,
    /// Authenticated wire-index snapshot captured before this request starts asynchronous work.
    pub(crate) namespaces: opcua_types::namespaces::NamespaceMap,
    /// Original native receipt used to derive this operation's deadline, absent during cleanup.
    pub(crate) operation_received_at: Option<std::time::Instant>,
    /// Original absolute service deadline, absent only for explicit session-cleanup contexts.
    pub(crate) operation_deadline: Option<std::time::Instant>,
    /// The full session object for the session responsible for this service call.
    pub(crate) session: Arc<RwLock<Session>>,
    /// The session ID for the session responsible for this service call.
    pub(crate) session_id: u32,
    /// The global `AuthManager` object.
    pub(crate) authenticator: Arc<dyn AuthManager>,
    /// The current user token.
    pub(crate) token: UserToken,
    /// Global type tree object.
    pub(crate) type_tree: Arc<RwLock<DefaultTypeTree>>,
    /// Wrapper to get a type tree
    pub(crate) type_tree_getter: Arc<dyn TypeTreeForUser>,
    /// Subscription cache, containing all subscriptions on the server.
    pub(crate) subscriptions: Arc<SubscriptionCache>,
    /// Server info object, containing configuration and other shared server
    /// state.
    pub(crate) info: Arc<ServerInfo>,
}

impl RequestContext {
    /// Get the type tree for the current user.
    pub fn get_type_tree_for_user<'a>(&'a self) -> Box<dyn TypeTreeReadContext + 'a> {
        self.type_tree_getter.get_type_tree_for_user(self)
    }

    /// Original monotonic native receipt; cleanup contexts deliberately have no write authority.
    pub fn operation_received_at(&self) -> Option<std::time::Instant> {
        self.operation_received_at
    }

    /// Original absolute native service deadline, retained unchanged through every queue.
    pub fn operation_deadline(&self) -> Option<std::time::Instant> {
        self.operation_deadline
    }

    /// Get the session object responsible for this service call.
    pub fn session(&self) -> &RwLock<Session> {
        &self.session
    }

    /// Get the session ID for the session responsible for this service call.
    pub fn session_id(&self) -> u32 {
        self.session_id
    }

    /// Get the global `AuthManager` object.
    pub fn authenticator(&self) -> &dyn AuthManager {
        self.authenticator.as_ref()
    }

    /// Get the current user token.
    pub fn user_token(&self) -> &UserToken {
        &self.token
    }

    /// Get the global type tree object. If your server needs per-user type trees,
    /// use `get_type_tree_for_user` instead.
    pub fn type_tree(&self) -> &RwLock<DefaultTypeTree> {
        &self.type_tree
    }

    /// Get the subscription cache.
    pub fn subscriptions(&self) -> &SubscriptionCache {
        &self.subscriptions
    }

    /// Get the server info object.
    pub fn info(&self) -> &ServerInfo {
        &self.info
    }
}

/// Resolve ordered metadata through admitted inputs/results and real owned provider futures.
pub(crate) async fn resolve_external_references(
    context: &RequestContext,
    node_managers: &NodeManagers,
    references: &[(&NodeId, BrowseDescriptionResultMask)],
) -> opcua_types::EncodingResult<
    opcua_types::admission::buffer::StagedVec<
        Option<opcua_types::admission::Decoded<NodeMetadata>>,
    >,
> {
    if !ng_gateway_runtime::admission::ByteBudget::is_same_domain(
        context.namespaces.allocation_budget(),
        &context.info.allocation_budget,
    ) {
        return Err(opcua_types::StatusCode::BadInvalidArgument.into());
    }
    if context
        .operation_deadline
        .is_some_and(|deadline| std::time::Instant::now() >= deadline)
    {
        return Err(opcua_types::StatusCode::BadTimeout.into());
    }
    let budget = context.namespaces.allocation_budget().clone();
    let scope = opcua_types::admission::DecodeScope::new(&budget);
    let mut requests = opcua_types::admission::buffer::StagedVec::new(&scope, references.len())?;
    let mut results = opcua_types::admission::buffer::StagedVec::new(&scope, references.len())?;
    requests.reserve(references.len())?;
    results.reserve(references.len())?;
    for (node_id, result_mask) in references {
        requests.push_with(|| {
            Ok(ExternalReferenceRequest::new(
                opcua_types::admission::Decoded::cloned(
                    *node_id,
                    opcua_types::admission::DecodeScope::new(&budget),
                )?,
                *result_mask,
            ))
        })?;
    }
    for manager in node_managers.iter() {
        if context
            .operation_deadline
            .is_some_and(|deadline| std::time::Instant::now() >= deadline)
        {
            return Err(opcua_types::StatusCode::BadTimeout.into());
        }
        // This filtered borrowed iterator is part of the enclosing admitted future frame.
        // It creates no reference Vec and never gives a manager another owner's input.
        let mut owned = OwnedMetadataInputs::new(requests.as_mut(), manager.as_ref()).peekable();
        if owned.peek().is_none() {
            continue;
        }
        let result = manager
            .resolve_external_references(context, &mut owned)?
            .instrument(debug_span!("resolve external references", node_manager = %manager.name()))
            .await;
        if context
            .operation_deadline
            .is_some_and(|deadline| std::time::Instant::now() >= deadline)
        {
            return Err(opcua_types::StatusCode::BadTimeout.into());
        }
        result?;
    }
    for request in requests {
        results.push_with(|| Ok(request.into_inner()))?;
    }
    Ok(results)
}
