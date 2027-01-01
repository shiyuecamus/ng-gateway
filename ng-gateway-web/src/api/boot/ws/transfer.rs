//! A transfer holds its immutable source until the terminal application receipt.
//! The latest live tree is consulted again only after that receipt.
use super::{
    common::Batch,
    shared_cache::{CacheWriter, SharedWsBodyCache, SharedWsBodyKey},
};
use crate::response::error::WebError;
use ng_gateway_contracts::management::{
    connection::{ApplicationState, DecimalU64, StreamReceipt},
    monitor::{
        FragmentBoundary, FragmentHeader, MonitorChange, MonitorCounts, MonitorDeviceView,
        MonitorFailure, MonitorSample, TransferKind,
    },
};
use ng_gateway_domain::{
    authentication::EffectivePermissionProjection,
    ports::observation::{
        ObservationBinding, ObservationCursor, ObservationSlots, ObservedDeviceState,
    },
};
use ng_gateway_models::key::SnapshotScope;
use std::{
    io::{ErrorKind as StdErrorKind, Result as StdResult},
    ops::ControlFlow,
    sync::Arc,
    time::{Duration, Instant},
};
use thiserror::Error;
use uuid::Uuid;

const MAX_PARTS: u32 = 4096;
const MAX_CHANGE_BYTES: usize = 96 * 1024 * 1024;
pub(super) const MAX_AGE: Duration = Duration::from_secs(120);
const MAX_IDLE: Duration = Duration::from_secs(30);

/// The four dimensions of the cache not supplied by the immutable source.
pub(super) struct Audience<'a> {
    pub request_id: &'a str,
    pub subscription_id: Uuid,
    pub permission: EffectivePermissionProjection,
    pub selection: [u8; 32],
    pub single_part: bool,
}

#[derive(Debug, Error)]
pub(super) enum TransferError {
    #[error("Monitor transfer stopped: {0:?}")]
    Device(MonitorFailure),
    #[error(transparent)]
    Connection(#[from] WebError),
}

#[derive(Clone, Copy, Default)]
struct Progress {
    part: u32,
    next_slot: u32,
    offset: u32,
    counts: [u32; 4],
    bytes: usize,
}

/// This candidate position is held by the exact in-flight batch. A failed
/// authorization check or discarded batch cannot mutate the source cursor.
pub(super) struct Advance {
    #[cfg(ng_measurement)]
    pub(super) receipt: StreamReceipt,
    progress: Progress,
    boundary: FragmentBoundary,
}

pub(super) struct Transfer {
    source: Arc<dyn ObservedDeviceState>,
    id: Uuid,
    base: Option<u64>,
    totals: [u32; 4],
    started: Instant,
    last_advance: Instant,
    progress: Progress,
}

impl Transfer {
    pub(super) fn new(
        source: Arc<dyn ObservedDeviceState>,
        base: Option<u64>,
    ) -> Result<Self, WebError> {
        if base.is_some_and(|version| version >= source.version()) {
            return Err(WebError::Conflict(
                "Non-increasing observation version".into(),
            ));
        }
        let mut totals = [0; 4];
        for scope in SnapshotScope::ALL {
            totals[scope.index()] =
                u32::try_from(source.scope_count(scope)).map_err(|_| WebError::PayloadTooLarge)?;
        }
        let now = Instant::now();
        Ok(Self {
            source,
            id: Uuid::new_v4(),
            base,
            totals,
            started: now,
            last_advance: now,
            progress: Progress::default(),
        })
    }

    /// Fragments and their receipts must retain the same pre-encoding cut.
    pub(super) fn binding(&self, slots: &ObservationSlots) -> ObservationBinding {
        ObservationBinding::FrozenDevice {
            slots: slots.clone(),
            id: self.source.device_id(),
            generation: self.source.activation_generation(),
            version: self.source.version(),
        }
    }

    pub(super) fn expired(&self) -> bool {
        self.started.elapsed() >= MAX_AGE || self.last_advance.elapsed() >= MAX_IDLE
    }

    /// Called only after all receipt identities and source generations passed.
    pub(super) fn acknowledge(&mut self, next: Advance) -> Option<ObservationCursor> {
        self.last_advance = Instant::now();
        self.progress = next.progress;
        (next.boundary == FragmentBoundary::Last).then(|| ObservationCursor {
            version: self.source.version(),
            activation_generation: self.source.activation_generation(),
        })
    }

    fn header<'a>(&'a self, audience: &Audience<'a>) -> FragmentHeader<'a> {
        let state = &self.source;
        let [telemetry, client, shared, server] = self.totals;
        FragmentHeader {
            request_id: audience.request_id,
            subscription_id: audience.subscription_id,
            transfer_id: self.id,
            part: self.progress.part,
            offset: self.progress.offset,
            transfer: self
                .base
                .map_or(TransferKind::Snapshot, |base| TransferKind::Delta {
                    base_version: DecimalU64(base),
                }),
            activation_generation: DecimalU64(state.activation_generation()),
            version: DecimalU64(state.version()),
            meta: MonitorDeviceView {
                id: state.device_id(),
                channel_id: state.channel_id(),
                device_name: state.device_name(),
            },
            totals: MonitorCounts {
                telemetry,
                client,
                shared,
                server,
            },
            last_update: state.last_update(),
        }
    }

    /// Failure to fit in a partially occupied batch defers this device with
    /// unchanged progress. Only an empty batch can prove a single item too large.
    pub(super) async fn append(
        &self,
        batch: &mut Batch,
        cache: &SharedWsBodyCache,
        audience: Audience<'_>,
        row_limit: usize,
    ) -> Result<Option<Advance>, TransferError> {
        if self.expired() {
            return Err(TransferError::Device(MonitorFailure::TransferExpired));
        }
        if self.progress.part >= MAX_PARTS {
            return Err(TransferError::Device(MonitorFailure::TransferLimit));
        }
        let header = self.header(&audience);
        let space = match batch.begin_fragment(&header) {
            Ok(Some(space)) => space,
            Ok(None) => return Ok(None),
            Err(WebError::PayloadTooLarge) => {
                return Err(TransferError::Device(MonitorFailure::ItemTooLarge))
            }
            Err(error) => return Err(error.into()),
        };
        let key = SharedWsBodyKey {
            cache_projection_key: audience.permission.cache_projection_key,
            policy_generation: audience.permission.policy_generation,
            activation_generation: header.activation_generation.0,
            device_id: header.meta.id,
            channel_id: header.meta.channel_id,
            totals: self.totals,
            base_version: self.base,
            version: header.version.0,
            format_version: 3,
            start: self.progress.next_slot,
            part: self.progress.part,
            selection: audience.selection,
            body_limit: space.limit,
            row_limit,
        };
        let encoded = cache
            .get_or_encode(key, |writer| self.encode(writer, row_limit))
            .await;
        let body = match encoded {
            Ok(body) => body,
            Err(error) => match error.kind() {
                StdErrorKind::FileTooLarge if !batch.is_empty() => {
                    batch.defer_fragment(space);
                    return Ok(None);
                }
                StdErrorKind::FileTooLarge => {
                    batch.defer_fragment(space);
                    return Err(TransferError::Device(MonitorFailure::ItemTooLarge));
                }
                StdErrorKind::PermissionDenied => {
                    return Err(WebError::Forbidden("Monitor permission changed".into()).into())
                }
                StdErrorKind::OutOfMemory | StdErrorKind::WouldBlock => {
                    return Err(WebError::TooManyRequests.into())
                }
                _ => return Err(WebError::from(error).into()),
            },
        };
        let mut progress = self.progress;
        let span = body.span;
        progress.part += 1;
        progress.offset = progress
            .offset
            .checked_add(span.len)
            .ok_or(WebError::PayloadTooLarge)?;
        progress.next_slot = span.next_slot;
        progress.bytes = progress.bytes.saturating_add(body.as_str().len());
        if progress.bytes > MAX_CHANGE_BYTES {
            batch.defer_fragment(space);
            return Err(TransferError::Device(MonitorFailure::TransferLimit));
        }
        for (i, count) in span.counts.iter().enumerate() {
            progress.counts[i] = progress.counts[i]
                .checked_add(*count)
                .filter(|n| *n <= self.totals[i])
                .ok_or_else(|| WebError::Conflict("Invalid observation coverage".into()))?;
        }
        let (boundary, state) = if progress.counts == self.totals {
            (FragmentBoundary::Last, ApplicationState::Applied)
        } else if progress.part == MAX_PARTS {
            batch.defer_fragment(space);
            return Err(TransferError::Device(MonitorFailure::TransferLimit));
        } else if audience.single_part {
            batch.defer_fragment(space);
            return Ok(None);
        } else if span.len != 0 && progress.next_slot > self.progress.next_slot {
            (FragmentBoundary::More, ApplicationState::Staged)
        } else {
            return Err(WebError::Conflict("Incomplete observation".into()).into());
        };
        let receipt = StreamReceipt {
            transfer_id: self.id,
            part: self.progress.part,
            state,
        };
        batch.finish_fragment(body.as_str(), boundary, receipt)?;
        Ok(Some(Advance {
            progress,
            boundary,
            #[cfg(ng_measurement)]
            receipt,
        }))
    }

    fn encode(&self, writer: &mut CacheWriter<'_>, row_limit: usize) -> StdResult<()> {
        let mut result = Ok(());
        let mut remaining = row_limit;
        let mut next = self.progress.next_slot;
        self.source.visit_from(next, &mut |slot, scope, sample| {
            let record = (|| {
                if slot < next {
                    return Err(StdErrorKind::InvalidData.into());
                }
                let sample =
                    MonitorSample::try_from(sample).map_err(|_| StdErrorKind::InvalidData)?;
                writer.append(
                    slot,
                    scope,
                    &MonitorChange::Upsert {
                        slot,
                        scope: scope.into(),
                        sample: &sample,
                    },
                )
            })();
            match record {
                Ok(true) => {
                    next = slot + 1;
                    remaining -= 1;
                    if remaining == 0 {
                        ControlFlow::Break(())
                    } else {
                        ControlFlow::Continue(())
                    }
                }
                Ok(false) => ControlFlow::Break(()),
                Err(error) => {
                    result = Err(error);
                    ControlFlow::Break(())
                }
            }
        });
        result
    }
}
