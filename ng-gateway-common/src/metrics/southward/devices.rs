//! Admitted configured device counters; recording never creates device identities.

use super::CollectBatchOutcome;
use ng_gateway_domain::{
    core::metrics::DeviceMetricsSnapshot,
    error::{NGError, NGResult},
};
use ng_gateway_runtime::admission::{ByteBudget, ByteLease};

use std::{
    alloc::Layout,
    fmt::{Debug, Formatter, Result as FmtResult},
};

/// Counter state is protected by the channel registry's mutex.
#[derive(Clone, Copy, Default)]
struct Counters {
    collect_success: u64,
    collect_fail: u64,
    collect_timeout: u64,
    report_success: u64,
    report_dropped: u64,
    report_fail: u64,
    last_report: u64,
    average_latency: u64,
    last_latency: u64,
    last_activity: u64,
    observed: bool,
}

/// Fixed metadata replaces a dynamically allocated hot-path deduplication set.
struct DeviceRow {
    id: i32,
    counters: Counters,
    seen_batch: u64,
    pending_drop: bool,
}

/// Fully allocated membership prepared before field activation.
pub struct PreparedDeviceMetrics {
    rows: Vec<DeviceRow>,
    /// Last field: descriptors retire before their original global admission.
    lease: ByteLease,
}

impl PreparedDeviceMetrics {
    /// Admit exact descriptor capacity before creating configured counter entries.
    pub fn new<I>(ids: I, budget: ByteBudget) -> NGResult<Self>
    where
        I: Clone + Iterator<Item = i32>,
    {
        let count = ids.clone().try_fold(0usize, |count, id| {
            if id <= 0 {
                return Err(NGError::ConfigurationError(
                    "invalid device metric identity".into(),
                ));
            }
            count.checked_add(1).ok_or_else(capacity)
        })?;
        let bytes = Layout::array::<DeviceRow>(count)
            .map_err(|_| capacity())?
            .size();
        let lease = budget.reserve(bytes).ok_or_else(capacity)?;
        let mut prepared = Self {
            rows: Vec::new(),
            lease,
        };
        prepared
            .rows
            .try_reserve_exact(count)
            .map_err(|_| capacity())?;
        if prepared.rows.capacity() != count {
            return Err(NGError::InitializationError(
                "device metric capacity contract changed".into(),
            ));
        }
        for id in ids {
            if id <= 0 || prepared.rows.len() == count {
                return Err(NGError::ConfigurationError(
                    "invalid device metric identity/cardinality".into(),
                ));
            }
            prepared.rows.push(DeviceRow {
                id,
                counters: Counters::default(),
                seen_batch: 0,
                pending_drop: false,
            });
        }
        if prepared.rows.len() != count {
            return Err(NGError::ConfigurationError(
                "device metric cardinality changed".into(),
            ));
        }
        prepared.rows.sort_unstable_by_key(|row| row.id);
        if prepared
            .rows
            .windows(2)
            .any(|pair| pair[0].id == pair[1].id)
        {
            return Err(NGError::ConfigurationError(
                "duplicate device metric identity".into(),
            ));
        }
        Ok(prepared)
    }

    /// Metadata retained by this prepared or installed configuration.
    pub fn retained_bytes(&self) -> usize {
        self.lease.bytes()
    }
}

/// One channel owns its configured rows until replacement or final handle drop.
#[derive(Default)]
pub(super) struct DeviceMetrics {
    prepared: Option<PreparedDeviceMetrics>,
    batch: u64,
}

impl Debug for DeviceMetrics {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> FmtResult {
        formatter
            .debug_struct("DeviceMetrics")
            .field(
                "configured",
                &self
                    .prepared
                    .as_ref()
                    .map_or(0, |prepared| prepared.rows.len()),
            )
            .finish_non_exhaustive()
    }
}

impl DeviceMetrics {
    /// Preserve counters for retained identities while atomically replacing membership.
    pub(super) fn install(&mut self, mut prepared: PreparedDeviceMetrics) {
        if let Some(previous) = &self.prepared {
            let mut cursor = 0usize;
            for row in &mut prepared.rows {
                while previous.rows.get(cursor).is_some_and(|old| old.id < row.id) {
                    cursor += 1;
                }
                if let Some(old) = previous.rows.get(cursor).filter(|old| old.id == row.id) {
                    row.counters = old.counters;
                }
            }
        }
        // PreparedDeviceMetrics drops its Vec before releasing the old lease.
        drop(self.prepared.replace(prepared));
        self.batch = 0;
    }

    fn next_batch(&mut self) -> u64 {
        if self.batch == u64::MAX {
            if let Some(prepared) = &mut self.prepared {
                for row in &mut prepared.rows {
                    row.seen_batch = 0;
                }
            }
            self.batch = 0;
        }
        self.batch += 1;
        self.batch
    }

    /// The host serializes this note and disposition under its ingress session lock.
    pub(super) fn note_drop(&mut self, device: i32) {
        if let Some(row) = self.row(device) {
            row.pending_drop = true;
        }
    }

    /// Return unique configured-device success/failure/drop counts for channel metrics.
    pub(super) fn report<I>(&mut self, ids: I, accepted: bool, now: u64) -> (u64, u64, bool)
    where
        I: Iterator<Item = i32>,
    {
        let batch = self.next_batch();
        let mut recorded = 0u64;
        let mut dropped = 0u64;
        let mut unknown = false;
        for id in ids {
            let Some(row) = self.row(id) else {
                unknown = true;
                continue;
            };
            if row.seen_batch == batch {
                continue;
            }
            row.seen_batch = batch;
            recorded += 1;
            let value = &mut row.counters;
            value.observed = true;
            if accepted {
                value.report_success = value.report_success.saturating_add(1);
            } else {
                value.report_fail = value.report_fail.saturating_add(1);
            }
            if row.pending_drop {
                value.report_dropped = value.report_dropped.saturating_add(1);
                dropped += 1;
                row.pending_drop = false;
            }
            value.last_report = now;
            value.last_activity = now;
        }
        (recorded, dropped, unknown)
    }

    /// Record every configured collection device once without creating missing entries.
    pub(super) fn collect<I>(&mut self, ids: I, outcome: CollectBatchOutcome)
    where
        I: IntoIterator<Item = i32>,
    {
        let batch = self.next_batch();
        for id in ids {
            let Some(row) = self.row(id) else { continue };
            if row.seen_batch == batch {
                continue;
            }
            row.seen_batch = batch;
            let value = &mut row.counters;
            value.observed = true;
            if outcome.ok {
                value.collect_success = value.collect_success.saturating_add(1);
            } else if outcome.is_timeout {
                value.collect_timeout = value.collect_timeout.saturating_add(1);
            } else {
                value.collect_fail = value.collect_fail.saturating_add(1);
            }
            value.last_latency = outcome.elapsed_ns;
            // The widened weighted sum cannot overflow and its average fits u64.
            value.average_latency = if value.average_latency == 0 {
                outcome.elapsed_ns
            } else {
                ((u128::from(value.average_latency) * 9 + u128::from(outcome.elapsed_ns)) / 10)
                    as u64
            };
            value.last_activity = outcome.now_ms;
        }
    }

    fn row(&mut self, id: i32) -> Option<&mut DeviceRow> {
        let prepared = self.prepared.as_mut()?;
        let index = prepared.rows.binary_search_by_key(&id, |row| row.id).ok()?;
        prepared.rows.get_mut(index)
    }

    /// Configured but unseen devices retain the existing absent-snapshot semantics.
    pub(super) fn snapshot(&self, id: i32) -> Option<DeviceMetricsSnapshot> {
        let prepared = self.prepared.as_ref()?;
        let index = prepared.rows.binary_search_by_key(&id, |row| row.id).ok()?;
        let value = &prepared.rows[index].counters;
        if !value.observed {
            return None;
        }
        Some(DeviceMetricsSnapshot {
            collect_success_total: value.collect_success,
            collect_fail_total: value.collect_fail,
            collect_timeout_total: value.collect_timeout,
            avg_collect_latency_ms: value.average_latency / 1_000_000,
            last_collect_latency_ms: value.last_latency / 1_000_000,
            report_success_total: value.report_success,
            report_dropped_total: value.report_dropped,
            report_fail_total: value.report_fail,
            last_report_ms: value.last_report,
            last_activity_ms: value.last_activity,
        })
    }
}

fn capacity() -> NGError {
    NGError::ResourceExhausted("device metrics metadata".into())
}
