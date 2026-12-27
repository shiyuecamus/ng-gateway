//! Dispatch a single Publish message synchronously. No delay, background
//! collector, or retained native reference beyond the callback.

use super::{CallbackBatch, CallbackSource, Reading, Timing};
use crate::commissioning::observation::{Signal, SignalView};
use arrayvec::ArrayVec;
use chrono::{DateTime, Utc};
use ng_gateway_models::commissioning::Acquisition;
use ng_gateway_sdk::{
    error::{DriverError, DriverResult},
    northward::NorthwardData,
    southward::types::Status,
};
use opcua_client::{MonitoredItem, MonitoredItemMap, OnSubscriptionNotificationCore};
use opcua_types::{
    DataChangeNotification, DataValue, NotificationMessage, StatusChangeNotification,
};
use std::sync::Arc;

/// One ordinary state page. Aliases are submitted whole even if a single
/// native item projects to more logical samples. No buffered partial message.
const WIDTH: usize = 64;

pub(super) struct Notifications {
    pub(super) source: Arc<CallbackSource>,
    pub(super) timing: Timing,
}

/// Client handles identify monitored items in this subscription, not point
/// addresses across sessions. Never fold two values for the same handle into
/// one latest-state commit, even if other items intervene.
#[derive(Default)]
struct Page<'a> {
    rows: ArrayVec<Reading<'a>, WIDTH>,
    bytes: usize,
}

impl<'a> Page<'a> {
    fn splits_before(&self, reading: &Reading<'_>, available: usize) -> bool {
        !self.rows.is_empty()
            && (self.rows.is_full()
                || reading.isolated()
                || self.bytes.saturating_add(reading.bytes) > available
                || self.rows.iter().any(|prior| prior.handle == reading.handle))
    }

    fn push(&mut self, reading: Reading<'a>) -> DriverResult<()> {
        let bytes = self
            .bytes
            .checked_add(reading.bytes)
            .ok_or_else(CallbackBatch::exhausted)?;
        self.rows
            .try_push(reading)
            .map_err(|_| CallbackBatch::exhausted())?;
        self.bytes = bytes;
        Ok(())
    }
}

impl OnSubscriptionNotificationCore for Notifications {
    fn on_subscription_notification(
        &mut self,
        notification: &NotificationMessage,
        items: MonitoredItemMap<'_>,
    ) {
        let received = Utc::now();
        for object in notification.notification_data.iter().flatten() {
            if let Some(change) = object.inner_as::<DataChangeNotification>() {
                if let Err(error) = self.changed(change, &items, received) {
                    tracing::warn!(%error, "OPC UA notification handoff rejected");
                    self.source.observation.mark_gap();
                    self.source.recover("opcua notification handoff rejected");
                    return;
                }
            } else if let Some(change) = object.inner_as::<StatusChangeNotification>() {
                if !change.status.is_good() {
                    tracing::warn!(
                        status = change.status.bits(),
                        "OPC UA subscription lost its baseline"
                    );
                    self.source.recover("opcua subscription status failure");
                    return;
                }
            }
        }
    }
}

impl Notifications {
    fn changed(
        &self,
        change: &DataChangeNotification,
        items: &MonitoredItemMap<'_>,
        received: DateTime<Utc>,
    ) -> DriverResult<()> {
        let source = &self.source;
        if source.ingress.generation().ok() != Some(source.generation) {
            return Ok(());
        }
        let mut page = Page::default();
        for notification in change.monitored_items.iter().flatten() {
            let handle = notification.client_handle;
            let Some(item) = items.get(handle) else {
                tracing::warn!(
                    handle,
                    "Unknown OPC UA monitored item in server notification"
                );
                source.observation.mark_gap();
                continue;
            };
            let Some(metas) = source
                .snapshot
                .node_to_meta
                .get(&item.item_to_monitor().node_id)
            else {
                source.observation.mark_gap();
                continue;
            };
            let reading = Reading::new(&source.snapshot, handle, metas, &notification.value)?;
            if reading.count == 0 {
                continue;
            }
            let available = source
                .staging
                .limit()
                .saturating_sub(source.staging.used_bytes());
            if page.splits_before(&reading, available) {
                self.publish(&mut page, items, received)?;
            }
            let isolated = reading.isolated();
            page.push(reading)?;
            if isolated {
                self.publish(&mut page, items, received)?;
            }
        }
        self.publish(&mut page, items, received)
    }

    fn publish(
        &self,
        page: &mut Page<'_>,
        items: &MonitoredItemMap<'_>,
        received: DateTime<Utc>,
    ) -> DriverResult<()> {
        if page.rows.is_empty() {
            return Ok(());
        }
        let source = &self.source;
        let batch = CallbackBatch::new(&source.snapshot, &page.rows, &source.staging, received)?;
        source
            .ingress
            .accept(source.generation, &batch.data)
            .map_err(|error| {
                DriverError::ExecutionError(format!("OPC UA publication rejected: {error}"))
            })?;
        if source.observation.enabled() {
            let mut samples = batch.data.as_slice();
            let views = page
                .rows
                .iter()
                .filter_map(|reading| {
                    let Some((aliases, rest)) = samples.split_at_checked(reading.count) else {
                        samples = &[];
                        source.observation.mark_gap();
                        return None;
                    };
                    samples = rest;
                    let Some(item) = items.get(reading.handle) else {
                        source.observation.mark_gap();
                        return None;
                    };
                    let acquisition = self.timing.acquisition(source, item, reading.data)?;
                    Some((aliases, reading.metas, acquisition))
                })
                .flat_map(|(aliases, metas, acquisition)| {
                    let enabled = metas.iter().filter(|meta| {
                        source
                            .snapshot
                            .devices
                            .get(&meta.device_id)
                            .is_some_and(|d| d.status == Status::Enabled)
                    });
                    enabled.zip(aliases).filter_map(move |(meta, row)| {
                        let sample = match row {
                            NorthwardData::Telemetry(value) => value.values.first(),
                            NorthwardData::Attributes(value) => value.client_attributes.first(),
                            _ => None,
                        };
                        match sample {
                            Some(sample) => Some(SignalView {
                                point: &meta.point,
                                sample,
                                acquisition,
                            }),
                            None => {
                                source.observation.mark_gap();
                                None
                            }
                        }
                    })
                });
            Signal::offer_batch(&source.observation, views);
        }
        page.rows.clear();
        page.bytes = 0;
        Ok(())
    }
}

impl Timing {
    /// A real DataValue may be reported at a different interval from the request.
    fn acquisition(
        &self,
        source: &CallbackSource,
        item: &MonitoredItem,
        data: &DataValue,
    ) -> Option<Acquisition> {
        let tap = &source.observation;
        let Some(revised) = self.revision.get() else {
            tap.mark_gap();
            return None;
        };
        // Part 4, Tables 176 and 177. Overflow only applies to InfoType=DataValue.
        if data
            .status
            .is_some_and(|status| status.bits() & 0x0c80 == 0x0480)
        {
            tap.mark_gap();
        }
        let Ok(revised_queue_size) = u32::try_from(item.queue_size()) else {
            tap.mark_gap();
            return None;
        };
        Some(Acquisition::OpcuaSubscription {
            requested_sampling_ms: self.sampling_ms,
            requested_publishing_ms: self.publishing_ms,
            requested_queue_size: self.queue_size,
            revised_sampling_ms: item.sampling_interval(),
            revised_publishing_ms: revised.as_secs_f64() * 1000.0,
            revised_queue_size,
            discard_oldest: item.discard_oldest(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::{super::owner_tests::aliases, *};
    use ng_gateway_models::value::data_type::DataType;
    use opcua_types::{DataValue, Variant};

    #[test]
    fn same_handle_with_intervening_samples_count_and_expansion_force_a_new_commit(
    ) -> DriverResult<()> {
        let (snapshot, metas) = aliases(DataType::Int32)?;
        let data = DataValue::value_only(Variant::Int32(5));
        let next = |handle| Reading::new(&snapshot, handle, &metas[..1], &data);
        let mut page = Page::default();
        for handle in [93, 7, 82, 4] {
            let row = next(handle)?;
            assert!(!page.splits_before(&row, usize::MAX));
            page.push(row)?;
        }
        assert!(page.splits_before(&next(7)?, usize::MAX));
        let point = next(5)?;
        let total = page.bytes + point.bytes;
        assert!(!page.splits_before(&point, total));
        assert!(page.splits_before(&point, total - 1));
        let aliases = Reading::new(&snapshot, 12, &metas, &data)?;
        assert!(page.splits_before(&aliases, usize::MAX));
        let variable = DataValue::value_only(Variant::String("payload".into()));
        assert!(page.splits_before(
            &Reading::new(&snapshot, 15, &metas[..1], &variable)?,
            usize::MAX
        ));
        for slot in page.rows.len()..WIDTH {
            page.push(next(100 + slot as u32)?)?;
        }
        assert!(page.splits_before(&point, usize::MAX));
        let retained = page.bytes;
        assert!(page.push(point).is_err());
        assert_eq!(page.bytes, retained);
        Ok(())
    }
}
