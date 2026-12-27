//! Both lab admission and production publication serialize on the same short commit lock.
//! No lock is held across the lifetime of a device connection.

use super::{stopping, ConfigurationCoordinator};
use ng_gateway_domain::{
    domain::commissioning::{
        task::{Progress, StationAddress},
        Authority,
    },
    error::{NGError, NGResult},
    ports::{commissioning::CommissioningStore, topology::ChannelInput},
};
use ng_gateway_models::commissioning::Protocol;
use parking_lot::Mutex;
use std::{
    collections::HashMap,
    net::SocketAddr,
    sync::{Arc, Weak},
};

/// The registry retains an unconfirmed close. A released task never blocks commissioning.
#[derive(Default)]
pub(super) struct Destinations(Mutex<HashMap<SocketAddr, Weak<Mutex<Progress>>>>);

impl Destinations {
    pub(super) fn require_free(&self, address: StationAddress) -> NGResult<()> {
        let mut targets = self.0.lock();
        targets.retain(|_, owner| {
            owner
                .upgrade()
                .is_some_and(|work| !work.lock().phase.released())
        });
        if targets.keys().any(|endpoint| address.overlaps(*endpoint)) {
            return Err(NGError::ConfigurationConflict(
                "stop the isolated connection and wait for confirmed release".into(),
            ));
        }
        Ok(())
    }
}

impl ConfigurationCoordinator {
    /// A newly created draft may still refer to an already operating station.
    pub(crate) async fn isolate(
        &self,
        store: &dyn CommissioningStore,
        access: Authority,
        endpoint: SocketAddr,
        progress: &Arc<Mutex<Progress>>,
    ) -> NGResult<()> {
        let _commit = tokio::select! {
            biased;
            _=self.before_commit_stop.cancelled()=>return Err(stopping()),
            guard=self.commit.lock()=>guard,
        };
        self.lab.require_free(StationAddress::Literal(endpoint))?;
        store.require_isolation(access, endpoint).await?;
        self.lab.0.lock().insert(endpoint, Arc::downgrade(progress));
        Ok(())
    }

    pub(super) fn destination(&self, channel: &ChannelInput) -> NGResult<StationAddress> {
        let entry = self
            .runtime
            .southward_registry
            .get(&channel.driver_id)
            .ok_or(NGError::ServiceUnavailable)?;
        let Ok(protocol) = entry.identity().driver_type.parse::<Protocol>() else {
            return Ok(StationAddress::NonTcp);
        };
        Ok(channel
            .model
            .as_ref()
            .map_or(StationAddress::Unknown(None), |model| {
                StationAddress::read(protocol, &model.driver_config)
            }))
    }

    pub(super) fn check_destination(&self, channel: &ChannelInput) -> NGResult<()> {
        if self.lab.0.lock().is_empty() {
            return Ok(());
        }
        self.lab.require_free(self.destination(channel)?)
    }
}
