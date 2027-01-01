//! Subscription synchronization helpers for northward applications.
//!
//! This module encapsulates state tracking and diff calculation logic that is
//! required when reconciling application subscriptions with the current southward
//! runtime state. It keeps NorthwardManager lean while providing reusable helpers
//! for future subscription-related workflows.

use crate::{
    northward::router::SubscriptionInfo,
    southward::{ConnectedDeviceSnapshot, SubscriptionFilter},
};
use chrono::{DateTime, Utc};
use dashmap::DashMap;
use ng_gateway_runtime::{
    admission::ByteBudget,
    allocation::{Buffer, Shared},
};
use ng_gateway_sdk::ingress::IngressGeneration;
use std::{
    io::{ErrorKind as StdErrorKind, Result as StdResult},
    sync::Arc,
};

/// Tracks the last known status of a device for a specific application.
#[derive(Debug, Clone)]
pub struct DeviceSyncState {
    /// Host generation whose lifecycle event was admitted to the app actor.
    pub generation: IngressGeneration,
    /// Last observed status.
    pub status: DeviceSyncStatus,
    /// Device name (cached for disconnect events).
    ///
    /// Stored as `Arc<str>` to minimise heap allocations when the same device
    /// name is referenced by multiple applications or events.
    pub device_name: Arc<str>,
    /// Device type (cached for disconnect events).
    ///
    /// Also stored as `Arc<str>` for the same sharing benefits as
    /// `device_name`.
    pub device_type: Arc<str>,
    /// Owning channel identifier.
    pub channel_id: i32,
    /// Last update timestamp.
    pub updated_at: DateTime<Utc>,
}

/// Enumerates the states maintained for subscription reconciliation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeviceSyncStatus {
    /// A `DeviceConnected` event was admitted; remote confirmation belongs to the actor.
    Connected,
    /// A `DeviceDisconnected` event was admitted; remote confirmation belongs to the actor.
    Disconnected,
}

/// Resulting plan for a subscription reconciliation pass.
///
/// The plan separates devices that require a fresh `DeviceConnected` emission from
/// those that must be disconnected. The connect path delegates to the southward
/// manager using the provided filter to minimise snapshot costs.
#[derive(Debug)]
pub struct SyncPlan {
    /// Filter describing devices that must emit `DeviceConnected`.
    pub connect_filter: Option<SubscriptionFilter>,
    /// Device identifiers that require a `DeviceDisconnected` event.
    pub disconnect_ids: Option<Shared<[i32]>>,
}

impl SyncPlan {
    /// Returns true when the plan would not emit any events.
    pub fn is_empty(&self) -> bool {
        self.connect_filter.is_none()
            && self
                .disconnect_ids
                .as_deref()
                .unwrap_or_default()
                .is_empty()
    }
    /// Admit one observed capacity; changing sources cannot overrun or silently retry it.
    pub(super) fn ids(
        original: &ByteBudget,
        capacity: usize,
        source: impl Iterator<Item = i32>,
    ) -> StdResult<Shared<[i32]>> {
        let mut data = Buffer::try_new(original, capacity, |_| 0)?;
        let mut length = 0;
        for value in source {
            let slot = data.get_mut(length).ok_or(StdErrorKind::WouldBlock)?;
            *slot = value;
            length += 1;
        }
        data[..length].sort_unstable();
        let mut unique = 0;
        for index in 0..length {
            if unique == 0 || data[index] != data[unique - 1] {
                data[unique] = data[index];
                unique += 1;
            }
        }
        Shared::try_new(original, || data).map(|value| value.map(move |data| &data[..unique]))
    }
}

/// In-memory tracker of device subscription states per application.
#[derive(Default)]
pub struct SubscriptionSyncTracker {
    states: DashMap<(i32, i32), DeviceSyncState>,
}

impl SubscriptionSyncTracker {
    /// Record the fact that an application observed a connected device.
    pub fn mark_connected(
        &self,
        app_id: i32,
        snapshot: &ConnectedDeviceSnapshot,
        generation: IngressGeneration,
    ) {
        self.states.insert(
            (app_id, snapshot.device_id),
            DeviceSyncState {
                generation,
                status: DeviceSyncStatus::Connected,
                device_name: Arc::clone(&snapshot.device_name),
                device_type: Arc::clone(&snapshot.device_type),
                channel_id: snapshot.channel_id,
                updated_at: Utc::now(),
            },
        );
    }

    /// Record the fact that an application observed a disconnected device.
    pub fn mark_disconnected(&self, app_id: i32, device_id: i32) {
        if let Some(mut entry) = self.states.get_mut(&(app_id, device_id)) {
            entry.status = DeviceSyncStatus::Disconnected;
            entry.updated_at = Utc::now();
        }
    }

    /// Retrieve cached state for a given `(app_id, device_id)` pair.
    pub fn get_state(&self, app_id: i32, device_id: i32) -> Option<DeviceSyncState> {
        self.states
            .get(&(app_id, device_id))
            .map(|entry| entry.value().clone())
    }

    /// Enumerate all device identifiers cached as connected for the provided app.
    pub fn connected_device_ids(
        &self,
        original: &ByteBudget,
        app_id: i32,
        include: impl Fn(i32, &DeviceSyncState) -> bool,
    ) -> StdResult<Option<Shared<[i32]>>> {
        let values = || {
            self.states.iter().filter_map(|entry| {
                let (key_app_id, id) = *entry.key();
                (key_app_id == app_id
                    && entry.status == DeviceSyncStatus::Connected
                    && include(id, entry.value()))
                .then_some(id)
            })
        };
        let count = values().count();
        if count == 0 {
            return Ok(None);
        }
        SyncPlan::ids(original, count, values()).map(Some)
    }

    /// Remove all cached state for the provided application.
    pub fn clear_app(&self, app_id: i32) {
        let keys: Vec<(i32, i32)> = self
            .states
            .iter()
            .filter_map(|entry| {
                let (key_app_id, device_id) = *entry.key();
                if key_app_id == app_id {
                    Some((key_app_id, device_id))
                } else {
                    None
                }
            })
            .collect();

        for key in keys.into_iter() {
            self.states.remove(&key);
        }
    }
}

/// Compute a reconciliation plan between the previous and current router states.
///
/// The computation is purely in-memory and does not access southward state.
pub fn compute_sync_plan(
    original: &ByteBudget,
    tracker: &SubscriptionSyncTracker,
    app_id: i32,
    previous: Option<&Shared<SubscriptionInfo>>,
    current: &Shared<SubscriptionInfo>,
) -> StdResult<Option<SyncPlan>> {
    if !current.is_admitted_by(original)
        || previous.is_some_and(|previous| !previous.is_admitted_by(original))
    {
        return Err(StdErrorKind::InvalidInput.into());
    }
    let mut connect_filter = None;
    let mut disconnect_ids = None;
    match (previous, current.all_devices) {
        (None, true) => connect_filter = Some(SubscriptionFilter::AllDevices),
        (None, false) | (Some(_), false) if previous.is_none_or(|value| value.all_devices) => {
            if !current.device_ids().is_empty() {
                connect_filter = Some(SubscriptionFilter::DeviceIds(
                    current.clone().map(|value| value.device_ids()),
                ));
            }
            if previous.is_some() {
                disconnect_ids = tracker.connected_device_ids(original, app_id, |id, _| {
                    current.device_ids().binary_search(&id).is_err()
                })?;
            }
        }
        (Some(previous), true) => {
            if !previous.all_devices {
                connect_filter = Some(SubscriptionFilter::AllDevices);
            }
        }
        (Some(previous), false) => {
            let added = difference(current.device_ids(), previous.device_ids());
            let count = added.clone().count();
            if count != 0 {
                connect_filter = Some(SubscriptionFilter::DeviceIds(SyncPlan::ids(
                    original, count, added,
                )?));
            }
            let removed = difference(previous.device_ids(), current.device_ids());
            let count = removed.clone().count();
            if count != 0 {
                disconnect_ids = Some(SyncPlan::ids(original, count, removed)?);
            }
        }
        (None, false) => {}
    }
    let plan = SyncPlan {
        connect_filter,
        disconnect_ids,
    };
    Ok((!plan.is_empty()).then_some(plan))
}

/// Merge sorted unique primary views without temporary membership tables.
fn difference<'a>(left: &'a [i32], right: &'a [i32]) -> impl Iterator<Item = i32> + Clone + 'a {
    let mut right = right.iter().peekable();
    left.iter().copied().filter(move |value| {
        while right.peek().is_some_and(|other| **other < *value) {
            right.next();
        }
        right.peek().is_none_or(|other| **other != *value)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use ng_gateway_models::generation::{ConfigEpoch, SessionEpoch};
    use std::{
        array,
        io::{Error as IoError, ErrorKind as StdErrorKind, Result as StdResult},
        ptr,
    };

    /// Existing admitted IDs can cross the actual sync boundary without another backing.
    #[test]
    fn full_original_initial_sync_shares_actual_primary_storage() -> StdResult<()> {
        let original = ByteBudget::try_new(64 * 1024 * 1024)?;
        let values: [i32; 4096] = array::from_fn(|index| index as i32);
        let current = SubscriptionInfo::new(&original, 7, false, Some(&values), 1)?;
        let tracker = SubscriptionSyncTracker::default();
        let occupied = original
            .reserve(original.limit() - original.used_bytes())
            .ok_or_else(|| IoError::from(StdErrorKind::OutOfMemory))?;
        let plan = compute_sync_plan(&original, &tracker, 7, None, &current)?
            .ok_or_else(|| IoError::from(StdErrorKind::NotFound))?;
        let Some(SubscriptionFilter::DeviceIds(ids)) = &plan.connect_filter else {
            return Err(StdErrorKind::InvalidData.into());
        };
        let alias = ptr::eq(ids.as_ptr(), current.device_ids().as_ptr());
        println!(
            "ACTUAL_SYNC_FULL_ORIGINAL limit={} used={} ids={} shared_primary={alias}",
            original.limit(),
            original.used_bytes(),
            ids.len()
        );
        assert!(
            alias,
            "actual sync filter copied IDs outside its occupied original domain"
        );
        let final_filter = plan.connect_filter.clone();
        drop(plan);
        drop(occupied);
        drop(current);
        assert!(original.used_bytes() >= 16 * 1024);
        drop(final_filter);
        assert_eq!(original.used_bytes(), 24);
        Ok(())
    }

    /// Diff backing is admitted before copy and checked against its exact original.
    #[test]
    fn changed_sync_ids_refuse_full_capacity_and_preserve_exact_differences() -> StdResult<()> {
        let original = ByteBudget::try_new(64 * 1024 * 1024)?;
        let tracker = SubscriptionSyncTracker::default();
        let previous = SubscriptionInfo::new(&original, 7, false, Some(&[1, 3, 5]), 0)?;
        let current = SubscriptionInfo::new(&original, 7, false, Some(&[3, 4, 7]), 0)?;
        let occupied = original
            .reserve(original.limit() - original.used_bytes())
            .ok_or_else(|| IoError::from(StdErrorKind::OutOfMemory))?;
        assert!(
            compute_sync_plan(&original, &tracker, 7, Some(&previous), &current)
                .is_err_and(|error| error.kind() == StdErrorKind::OutOfMemory)
        );
        assert_eq!(original.used_bytes(), original.limit());
        drop(occupied);
        let plan = compute_sync_plan(&original, &tracker, 7, Some(&previous), &current)?
            .ok_or_else(|| IoError::from(StdErrorKind::NotFound))?;
        let Some(SubscriptionFilter::DeviceIds(ids)) = &plan.connect_filter else {
            return Err(StdErrorKind::InvalidData.into());
        };
        assert_eq!(&ids[..], &[4, 7]);
        assert_eq!(plan.disconnect_ids.as_deref(), Some(&[1, 5][..]));
        let before = original.used_bytes();
        assert!(SyncPlan::ids(&original, 1, [1, 2].into_iter())
            .is_err_and(|error| error.kind() == StdErrorKind::WouldBlock));
        assert_eq!(original.used_bytes(), before);
        let foreign = ByteBudget::try_new(original.limit())?;
        assert!(!ids.is_admitted_by(&foreign));
        assert!(ids.is_admitted_by(&original));
        drop(plan);
        drop(previous);
        drop(current);
        assert_eq!(original.used_bytes(), 24);
        Ok(())
    }

    /// All-to-specific reconciliation keeps original tracker status and selected IDs.
    #[test]
    fn all_to_specific_tracker_ids_are_admitted_and_filtered() -> StdResult<()> {
        let original = ByteBudget::try_new(64 * 1024 * 1024)?;
        let tracker = SubscriptionSyncTracker::default();
        for id in [4, 7] {
            tracker.states.insert(
                (7, id),
                DeviceSyncState {
                    generation: IngressGeneration {
                        config_epoch: ConfigEpoch::initial(),
                        session_epoch: SessionEpoch::from_raw(2).expect("nonzero test epoch"),
                    },
                    status: DeviceSyncStatus::Connected,
                    device_name: Arc::from("fixture"),
                    device_type: Arc::from("fixture"),
                    channel_id: 1,
                    updated_at: Utc::now(),
                },
            );
        }
        let previous = SubscriptionInfo::new(&original, 7, true, None, 0)?;
        let current = SubscriptionInfo::new(&original, 7, false, Some(&[4]), 0)?;
        let plan = compute_sync_plan(&original, &tracker, 7, Some(&previous), &current)?
            .ok_or_else(|| IoError::from(StdErrorKind::NotFound))?;
        assert_eq!(plan.disconnect_ids.as_deref(), Some(&[7][..]));
        drop(plan);
        drop(previous);
        drop(current);
        assert_eq!(original.used_bytes(), 24);
        Ok(())
    }
}
