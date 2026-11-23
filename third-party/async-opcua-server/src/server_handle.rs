use std::{
    sync::{atomic::AtomicU8, Arc},
    time::{Duration, Instant},
};

use opcua_nodes::DefaultTypeTree;
use tokio_util::sync::CancellationToken;
use tracing::info;

use opcua_core::sync::RwLock;
use opcua_types::{AttributeId, DataValue, LocalizedText, VariableId};

use crate::{reverse_connect::ReverseConnectHandle, ServerStatusWrapper};

use super::{
    info::ServerInfo, node_manager::NodeManagers, session::manager::SessionManager,
    SubscriptionCache,
};

/// Reference to a server instance containing tools to modify the server
/// while it is running.
#[derive(Clone)]
pub struct ServerHandle {
    info: Arc<ServerInfo>,
    service_level: Arc<AtomicU8>,
    subscriptions: Arc<SubscriptionCache>,
    node_managers: NodeManagers,
    session_manager: Arc<RwLock<SessionManager>>,
    type_tree: Arc<RwLock<DefaultTypeTree>>,
    token: CancellationToken,
    /// Actual admitted status authority; mutations and their errors belong to this owner.
    pub status: opcua_types::admission::shared::SharedDecoded<ServerStatusWrapper>,
    reverse_connect: ReverseConnectHandle,
}

impl ServerHandle {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        info: Arc<ServerInfo>,
        service_level: Arc<AtomicU8>,
        subscriptions: Arc<SubscriptionCache>,
        node_managers: NodeManagers,
        session_manager: Arc<RwLock<SessionManager>>,
        type_tree: Arc<RwLock<DefaultTypeTree>>,
        status: opcua_types::admission::shared::SharedDecoded<ServerStatusWrapper>,
        token: CancellationToken,
        reverse_connect: ReverseConnectHandle,
    ) -> Self {
        Self {
            info,
            service_level,
            subscriptions,
            node_managers,
            session_manager,
            type_tree,
            status,
            token,
            reverse_connect,
        }
    }

    /// Get a reference to the ServerInfo, containing configuration and other shared server data.
    pub fn info(&self) -> &Arc<ServerInfo> {
        &self.info
    }

    /// Get a reference to the subscription cache.
    pub fn subscriptions(&self) -> &Arc<SubscriptionCache> {
        &self.subscriptions
    }

    /// Set the service level, properly notifying subscribed clients of the change.
    pub fn set_service_level(&self, sl: u8) -> opcua_types::EncodingResult<()> {
        self.service_level
            .store(sl, std::sync::atomic::Ordering::Relaxed);
        self.subscriptions
            .notify_data_change(
                [(
                    opcua_types::admission::DecodeScope::new(&self.info.allocation_budget)
                        .finish(DataValue::new_now(sl)),
                    &VariableId::ServerServiceLevel.into(),
                    AttributeId::Value,
                )]
                .into_iter(),
            )?
            .ensure_success()
    }

    /// Get a reference to the node managers on the server.
    pub fn node_managers(&self) -> &NodeManagers {
        &self.node_managers
    }

    /// Get a reference to the session manager, containing all currently active sessions.
    pub fn session_manager(&self) -> &RwLock<SessionManager> {
        &self.session_manager
    }

    /// Get a reference to the type tree, containing shared information about types in the server.
    pub fn type_tree(&self) -> &RwLock<DefaultTypeTree> {
        &self.type_tree
    }

    /// Get the cancellation token.
    pub fn token(&self) -> &CancellationToken {
        &self.token
    }

    /// Signal the server to stop.
    pub fn cancel(&self) {
        self.token.cancel();
    }

    /// Shorthand for getting the index of a namespace defined in the global server type tree.
    pub fn get_namespace_index(&self, namespace: &str) -> Option<u16> {
        self.type_tree.read().namespaces().get_index(namespace)
    }

    /// Tell the server to stop after `time` has elapsed. This will
    /// update the `SecondsTillShutdown` variable on the server as needed.
    pub fn shutdown_after(
        &self,
        time: Duration,
        reason: &LocalizedText,
    ) -> opcua_types::EncodingResult<()> {
        let deadline = Instant::now().checked_add(time).ok_or_else(|| {
            opcua_types::Error::new(
                opcua_types::StatusCode::BadOutOfRange,
                "Shutdown deadline overflow",
            )
        })?;
        self.status.schedule_shutdown(reason, deadline)?;
        let token = self.token.clone();
        info!("Shutting down server in {time:?}");
        tokio::task::spawn(async move {
            tokio::time::sleep_until(deadline.into()).await;
            token.cancel();
        });
        Ok(())
    }

    /// Add a reverse connect target to the server.
    /// If a target with the same ID has already been added, this does nothing.
    pub fn add_reverse_connect_target(
        &self,
        target: crate::reverse_connect::ReverseConnectTargetConfig,
    ) {
        self.reverse_connect.add_target(target);
    }

    /// Remove a reverse connect target from the server.
    /// If the target does not exist, this does nothing.
    ///
    /// This will not disconnect any existing connections to the target,
    /// only prevent new ones from being established.
    pub fn remove_reverse_connect_target(&self, id: &str) {
        self.reverse_connect.remove_target(id);
    }
}
