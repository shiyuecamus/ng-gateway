//! Live reads and ownership of scope and point notifications.

use crate::{
    admission::ByteBudget,
    allocation::{Buffer, Shared},
    error::{NorthwardError, NorthwardResult},
    ffi::{
        abi::{NG_STATUS_RESOURCE_LIMIT, NG_STATUS_RESOURCE_RETIRED},
        runtime_changes::NativeRuntimeChanges,
    },
    northward::model::{PointMeta, PointSnapshot},
    southward::{RuntimeDelta, RuntimePoint},
};

use std::{io::Result as StdResult, ops::Deref, sync::Arc};
use tokio::sync::broadcast::{error::RecvError, Receiver};

/// A change requiring a read of this application's currently authorized scope.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScopeChange {
    App(i32),
    All,
}

/// Changed point identities, or a request to rebuild from current allowed metadata.
#[derive(Clone, Debug)]
pub enum PointChange {
    Batch {
        device_id: i32,
        added: Option<Shared<[i32]>>,
        updated: Option<Shared<[i32]>>,
        removed: Option<Shared<[i32]>>,
    },
    Rescan,
}

/// A local or native scope subscription with the same rescan and terminal meanings.
pub enum ScopeChanges {
    Local {
        app_id: i32,
        receiver: Receiver<ScopeChange>,
    },
    Native(NativeRuntimeChanges<ScopeChange>),
}

impl ScopeChanges {
    /// Receive one hint or the actual subscription end.
    pub async fn next(&mut self) -> NorthwardResult<Option<ScopeChange>> {
        match self {
            Self::Local { app_id, receiver } => loop {
                match receiver.recv().await {
                    Ok(ScopeChange::App(changed)) if changed != *app_id => continue,
                    Ok(change) => return Ok(Some(change)),
                    Err(RecvError::Closed) => return Ok(None),
                    Err(RecvError::Lagged(_)) => {
                        *receiver = receiver.resubscribe();
                        return Ok(Some(ScopeChange::All));
                    }
                }
            },
            Self::Native(changes) => changes.next().await.map_err(callback_error),
        }
    }
}

/// An original app's point changes with typed identity batches.
pub enum PointChanges {
    Local {
        receiver: Receiver<RuntimeDelta>,
        original: ByteBudget,
        permits: Arc<dyn Fn(i32) -> bool + Send + Sync>,
    },
    Native(NativeRuntimeChanges<PointChange>),
}

impl PointChanges {
    /// Receive a current authorized batch, a rescan hint, or terminal end.
    pub async fn next(&mut self) -> NorthwardResult<Option<PointChange>> {
        match self {
            Self::Native(changes) => changes.next().await.map_err(callback_error),
            Self::Local {
                receiver,
                original,
                permits,
            } => loop {
                match receiver.recv().await {
                    Ok(RuntimeDelta::PointsChanged {
                        device,
                        added,
                        updated,
                        removed,
                    }) => {
                        let device_id = device.id();
                        if !permits(device_id) {
                            continue;
                        }
                        let lists =
                            [added, updated, removed].map(|points| point_ids(original, &points));
                        let change = match lists {
                            [Ok(added), Ok(updated), Ok(removed)] => PointChange::Batch {
                                device_id,
                                added,
                                updated,
                                removed,
                            },
                            _ => PointChange::Rescan,
                        };
                        return Ok(Some(change));
                    }
                    Ok(_) => continue,
                    Err(RecvError::Closed) => return Ok(None),
                    Err(RecvError::Lagged(_)) => {
                        *receiver = receiver.resubscribe();
                        return Ok(Some(PointChange::Rescan));
                    }
                }
            },
        }
    }
}

fn point_ids(
    original: &ByteBudget,
    points: &[Arc<dyn RuntimePoint>],
) -> StdResult<Option<Shared<[i32]>>> {
    if points.is_empty() {
        return Ok(None);
    }
    let ids = Buffer::try_new(original, points.len(), |index| points[index].id())?;
    Shared::try_from_slice(original, &ids).map(Some)
}

pub(crate) fn callback_error(status: u32) -> NorthwardError {
    match status {
        NG_STATUS_RESOURCE_RETIRED => NorthwardError::NotConnected,
        NG_STATUS_RESOURCE_LIMIT => NorthwardError::ResourceExhausted {
            resource: "native runtime metadata or notification".into(),
        },
        code => NorthwardError::RuntimeError {
            reason: format!("Native runtime callback returned status {code}"),
        },
    }
}

/// Original per-app runtime authority for indexed metadata and live notifications.
pub trait NorthwardRuntimeApi: Send + Sync {
    /// Get metadata only while the current app subscribes to the point's device.
    fn get_point_meta(&self, point_id: i32) -> NorthwardResult<Option<PointSnapshot>>;

    /// Recheck authorization and all fields of an already materialized point.
    /// Native receivers compare the host's borrowed row without copying strings.
    fn point_is_current(&self, expected: &PointMeta) -> NorthwardResult<bool> {
        Ok(self
            .get_point_meta(expected.point_id)?
            .is_some_and(|point| point.as_ref() == expected))
    }

    /// Resolve a path only within this app's current scope.
    fn get_point_meta_by_path(
        &self,
        channel_name: &str,
        device_name: &str,
        point_key: &str,
    ) -> NorthwardResult<Option<PointSnapshot>>;

    /// Observe authorized changes to the point definitions.
    fn subscribe_point_changes(&self) -> NorthwardResult<PointChanges>;

    /// List only metadata currently visible to this app.
    fn list_point_meta(&self) -> NorthwardResult<PointList>;

    /// Observe subscription changes before rescanning current metadata.
    fn subscribe_scope_changes(&self) -> NorthwardResult<ScopeChanges>;
}

/// One point snapshot array with the original backing of the query.
pub enum PointList {
    /// Results already retained by the local core.
    Local(Vec<PointSnapshot>),
    /// Results admitted before the C receiver copied the array.
    Native(Buffer<PointSnapshot>),
}

impl Deref for PointList {
    type Target = [PointSnapshot];

    fn deref(&self) -> &Self::Target {
        match self {
            Self::Local(points) => points,
            Self::Native(points) => points,
        }
    }
}
