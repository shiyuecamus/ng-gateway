//! The SDK's scoped runtime interface backed by the installing C host.

use super::{
    abi::{
        NgHostPointMetadata, NgHostRuntimeChanges, NG_STATUS_INVALID_BUFFER,
        NG_STATUS_RESOURCE_LIMIT,
    },
    operation::Retained,
    point_metadata::NativePointMetadata,
    runtime_changes::{NativeNotice, NativeRuntimeChanges},
};
use crate::{
    admission::ByteBudget,
    error::NorthwardResult,
    northward::{
        model::{PointMeta, PointSnapshot},
        runtime_api::{callback_error, NorthwardRuntimeApi, PointChanges, PointList, ScopeChanges},
    },
};

use std::{
    num::NonZeroU64,
    sync::atomic::{AtomicU64, Ordering},
};

/// The installed app's own metadata and live notifications.
pub struct NativeRuntimeApi {
    metadata: NativePointMetadata,
    notices: NgHostRuntimeChanges,
    _notice_provider: Retained,
    original: ByteBudget,
    next_subscription: AtomicU64,
}

// SAFETY: The retained provider owns its exact callback table and permits shared native use.
unsafe impl Send for NativeRuntimeApi {}
// SAFETY: Each subscription and indexed lookup receives its own per-call owned context.
unsafe impl Sync for NativeRuntimeApi {}

impl NativeRuntimeApi {
    /// Retain the installing application's original host runtime inputs.
    ///
    /// # Safety
    /// Both tables were published by the trusted installing host for this exact application.
    pub unsafe fn from_abi(
        metadata: NgHostPointMetadata,
        notices: NgHostRuntimeChanges,
        original: &ByteBudget,
    ) -> NorthwardResult<Self> {
        if notices.generation == 0
            || notices.subscribe.is_none()
            || notices.cancel.is_none()
            || notices.release.is_none()
        {
            return Err(callback_error(NG_STATUS_INVALID_BUFFER));
        }
        // SAFETY: Both exact contexts remain published through their retained handoff.
        let metadata =
            unsafe { NativePointMetadata::from_abi(metadata, original) }.map_err(callback_error)?;
        // SAFETY: The host lends the notice owner until the retained reference has been acquired.
        let notice_provider = unsafe { Retained::open(notices.owner) }.map_err(callback_error)?;
        Ok(Self {
            metadata,
            notices,
            _notice_provider: notice_provider,
            original: original.clone(),
            next_subscription: AtomicU64::new(1),
        })
    }

    fn subscribe<T: NativeNotice>(&self) -> NorthwardResult<NativeRuntimeChanges<T>> {
        let id = self
            .next_subscription
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
            .ok()
            .and_then(NonZeroU64::new)
            .ok_or_else(|| callback_error(NG_STATUS_RESOURCE_LIMIT))?;
        // SAFETY: This client retains the actual installing app's notification provider.
        unsafe { NativeRuntimeChanges::subscribe(self.notices, &self.original, id) }
            .map_err(callback_error)
    }
}

impl NorthwardRuntimeApi for NativeRuntimeApi {
    fn get_point_meta(&self, point_id: i32) -> NorthwardResult<Option<PointSnapshot>> {
        self.metadata.by_id(point_id).map_err(callback_error)
    }

    fn point_is_current(&self, expected: &PointMeta) -> NorthwardResult<bool> {
        self.metadata.matches(expected).map_err(callback_error)
    }

    fn get_point_meta_by_path(
        &self,
        channel_name: &str,
        device_name: &str,
        point_key: &str,
    ) -> NorthwardResult<Option<PointSnapshot>> {
        self.metadata
            .by_path(channel_name, device_name, point_key)
            .map_err(callback_error)
    }

    fn subscribe_point_changes(&self) -> NorthwardResult<PointChanges> {
        self.subscribe().map(PointChanges::Native)
    }

    fn list_point_meta(&self) -> NorthwardResult<PointList> {
        self.metadata
            .list()
            .map(PointList::Native)
            .map_err(callback_error)
    }

    fn subscribe_scope_changes(&self) -> NorthwardResult<ScopeChanges> {
        self.subscribe().map(ScopeChanges::Native)
    }
}
