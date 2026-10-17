//! Original collection planning, complete alias projection and owned native reads.
use crate::{
    handle::EthernetIpHandle,
    pool::EipSessionPool,
    types::{EthernetIpDevice, EthernetIpPoint},
    value_codec,
};
use chrono::{DateTime, Utc};
use futures::{stream::FuturesUnordered, StreamExt};
use ng_gateway_sdk::{
    collection::{CollectionContext, CollectionOutcome},
    error::{DriverError, DriverResult},
    northward::buffer::DeviceBuffers,
    sample::PointSample,
    southward::{CollectItem, RuntimePoint},
};
use rust_ethernet_ip::{
    request::{RequestOptions, ScalarRead},
    scalar::read::{
        types::{ReadTarget, ReadTypes},
        ReadBatch, ReadPlan,
    },
};
use std::{
    collections::{HashMap, HashSet},
    ops::Range,
    sync::Arc,
    time::{Duration, Instant},
};

struct Group<'a> {
    first: &'a EthernetIpPoint,
    storage: ReadTypes,
    aliases: Vec<&'a EthernetIpPoint>,
}
impl EthernetIpHandle {
    pub(crate) async fn collect(
        &self,
        items: &[CollectItem],
        context: CollectionContext,
    ) -> DriverResult<CollectionOutcome> {
        let deadline = Instant::now()
            .checked_add(Duration::from_millis(self.inner.config.timeout))
            .ok_or_else(|| invalid("collection deadline overflow"))?;
        let context = context.with_deadline(deadline);
        context.run(self.read_and_project(items, &context)).await
    }

    /// Own one bounded native work scope, preserving original cancellation and retirement proof.
    async fn read_batch(
        &self,
        pool: Arc<EipSessionPool>,
        context: &CollectionContext,
        batch: ReadBatch<'_>,
    ) -> DriverResult<(Range<usize>, Vec<ScalarRead>)> {
        let slot = pool.pick()?;
        let mut lease = tokio::select! {
            biased;
            _ = pool.cancellation.cancelled() => return Err(DriverError::ServiceUnavailable),
            result = tokio::time::timeout_at(context.deadline().into(), slot.client.lock()) =>
                result.map_err(|_| DriverError::Timeout(Duration::ZERO))?,
        };
        context.remaining()?;
        pool.check()?;
        let client = lease.take().ok_or_else(|| {
            pool.retire();
            DriverError::ServiceUnavailable
        })?;
        let retirement = pool.cancellation.clone().drop_guard();
        let options = RequestOptions::new(
            context.deadline(),
            context.cancellation().clone(),
            pool.cancellation.clone(),
            self.inner.config.message_mode.into(),
            self.inner.config.max_response_bytes,
            self.inner.config.scalar_profile()?,
            (&self.inner.config).into(),
        )
        .map_err(|error| invalid(&error.to_string()))?;
        match client.read_scalar_batch(&batch, options).await {
            Ok(completion) => {
                if pool.check().is_ok() {
                    *lease = Some(completion.client);
                    drop(retirement.disarm());
                }
                Ok((batch.input_range(), completion.values))
            }
            Err(error) => {
                pool.retire();
                Err(DriverError::SessionError(error.to_string()))
            }
        }
    }

    /// Keep the original collection capability across planning, I/O and projection.
    async fn read_and_project(
        &self,
        items: &[CollectItem],
        context: &CollectionContext,
    ) -> DriverResult<CollectionOutcome> {
        let pool = self.load_pool()?;
        let profile = self.inner.config.scalar_profile()?;
        let mut count = 0usize;
        let mut metadata_bytes = 0usize;
        let mut string_projections = 0usize;
        // Count borrowed immutable metadata before allocating plans or native results.
        for (device, points) in items {
            context.remaining()?;
            if points.is_empty() {
                continue;
            }
            metadata_bytes = metadata_bytes
                .checked_add(device.device_name().len())
                .ok_or_else(|| invalid("device metadata byte capacity overflow"))?;
            for point in points.iter() {
                count = count
                    .checked_add(1)
                    .filter(|count| *count <= self.inner.config.max_points)
                    .ok_or_else(|| DriverError::ResourceExhausted {
                        resource: "CIP collection points".into(),
                    })?;
                let point = point
                    .downcast_ref::<EthernetIpPoint>()
                    .ok_or_else(|| invalid("foreign point type"))?;
                metadata_bytes = metadata_bytes
                    .checked_add(point.target.name.len())
                    .and_then(|size| size.checked_add(point.key.len()))
                    .ok_or_else(|| invalid("metadata byte capacity overflow"))?;
                if point.wire_data_type() == ng_gateway_sdk::southward::types::DataType::String
                    || point.logical_data_type()
                        == ng_gateway_sdk::southward::types::DataType::String
                {
                    string_projections += 1;
                }
            }
        }
        if count == 0 {
            return Err(invalid("empty collection"));
        }
        let fixed =
            std::mem::size_of::<PointSample>() * 2 + std::mem::size_of::<Group<'_>>() * 2 + 1024;
        let staging_bytes = count
            .checked_mul(fixed)
            .and_then(|bytes| {
                string_projections
                    .checked_mul(profile.max_decoded_bytes().max(512) * 2)
                    .and_then(|strings| bytes.checked_add(strings))
            })
            .and_then(|bytes| {
                metadata_bytes
                    .checked_mul(3)
                    .and_then(|metadata| bytes.checked_add(metadata))
            })
            .and_then(|bytes| {
                self.inner
                    .config
                    .max_response_bytes
                    .checked_mul(pool.len())
                    .and_then(|responses| responses.checked_mul(3))
                    .and_then(|responses| bytes.checked_add(responses))
            })
            .filter(|bytes| *bytes <= self.inner.config.max_pending_bytes)
            .ok_or_else(|| invalid("collection exceeds original staging capacity"))?;
        let staging =
            self.staging
                .reserve(staging_bytes)
                .ok_or_else(|| DriverError::ResourceExhausted {
                    resource: "shared CIP pending ingress".into(),
                })?;
        let mut groups: Vec<Group<'_>> = Vec::with_capacity(count);
        let mut by_path: HashMap<&[u8], usize> = HashMap::with_capacity(count);
        let mut identities = HashSet::with_capacity(count);
        let mut buffers = HashMap::new();
        for (device, points) in items {
            if points.is_empty() {
                continue;
            }
            let device = device
                .downcast_ref::<EthernetIpDevice>()
                .ok_or_else(|| invalid("foreign device type"))?;
            if device.channel_id != self.inner.id {
                return Err(invalid("foreign device channel"));
            }
            buffers
                .entry(device.id)
                .or_insert_with(|| DeviceBuffers::new(device.device_name.clone()));
            for point in points.iter() {
                let point = point
                    .downcast_ref::<EthernetIpPoint>()
                    .ok_or_else(|| invalid("foreign point type"))?;
                if point.device_id != device.id || !point.readable() || !identities.insert(point.id)
                {
                    return Err(invalid("invalid point identity/access"));
                }
                if identities.len() > self.inner.config.max_points {
                    return Err(DriverError::ResourceExhausted {
                        resource: "CIP collection points".into(),
                    });
                }
                let path = &point.target.address;
                if let Some(&index) = by_path.get(path.read_path()) {
                    groups[index].storage = groups[index].storage | point.target.read_types;
                    groups[index].aliases.push(point);
                } else {
                    by_path.insert(path.read_path(), groups.len());
                    groups.push(Group {
                        first: point,
                        storage: point.target.read_types,
                        aliases: Vec::new(),
                    });
                }
            }
        }
        if groups.is_empty() {
            return Err(invalid("empty collection"));
        }
        let targets = groups
            .iter()
            .map(|group| ReadTarget::new(&group.first.target.address, group.storage))
            .collect::<rust_ethernet_ip::Result<Vec<_>>>()
            .map_err(|error| invalid(&error.to_string()))?;
        let plan = ReadPlan::new(&targets, self.inner.config.batch_size)
            .map_err(|error| invalid(&error.to_string()))?;
        let mut batches = plan.into_iter();
        let mut reads = FuturesUnordered::new();
        for batch in batches.by_ref().take(pool.len()) {
            reads.push(self.read_batch(Arc::clone(&pool), context, batch));
        }
        while let Some(result) = reads.next().await {
            let (batch, values) = result?;
            if let Some(next) = batches.next() {
                reads.push(self.read_batch(Arc::clone(&pool), context, next));
            }
            if values.len() != batch.len() {
                pool.retire();
                return Err(invalid("native read coverage mismatch"));
            }
            for (index, result) in batch.zip(values) {
                let group = &groups[index];
                let value = match result.value {
                    Ok(value) => value,
                    Err(error) => {
                        tracing::warn!(tag=group.first.target.address.read_name(),%error,"Native scalar leaf unavailable; host coverage records missing points");
                        continue;
                    }
                };
                let received = DateTime::<Utc>::from(result.received_at);
                let raw = match value_codec::NativeValue::try_from(&value) {
                    Ok(raw) => raw,
                    Err(error) => {
                        tracing::warn!(tag=group.first.target.address.read_name(),%error,"Native scalar is not an admitted host value");
                        continue;
                    }
                };
                for point in std::iter::once(group.first).chain(group.aliases.iter().copied()) {
                    context.remaining()?;
                    let projected = match point.target.address.project(&value, result.source_type) {
                        Ok(std::borrow::Cow::Borrowed(_)) => raw.project(
                            point.wire_data_type(),
                            point.logical_data_type(),
                            &point.transform,
                        ),
                        Ok(std::borrow::Cow::Owned(selected)) => {
                            value_codec::NativeValue::try_from(&selected).and_then(|selected| {
                                selected.project(
                                    point.wire_data_type(),
                                    point.logical_data_type(),
                                    &point.transform,
                                )
                            })
                        }
                        Err(error) => Err(invalid(&error.to_string())),
                    };
                    match projected {
                        Ok(value) => buffers
                            .get_mut(&point.device_id)
                            .ok_or_else(|| invalid("missing admitted device"))?
                            .push(
                                point.r#type,
                                PointSample::observed(
                                    point.id,
                                    Arc::from(point.key.as_str()),
                                    value,
                                    received,
                                ),
                            ),
                        Err(error) => {
                            tracing::warn!(point_id=point.id,%error,"CIP scalar projection rejected; host coverage records missing point")
                        }
                    }
                }
            }
        }
        context.remaining()?;
        pool.check()?;
        let now = Utc::now();
        let mut ids: Vec<_> = buffers.keys().copied().collect();
        ids.sort_unstable();
        let mut data = Vec::new();
        for id in ids {
            if let Some(buffer) = buffers.remove(&id) {
                data.extend(buffer.into_northward(id, now));
            }
        }
        // The host result obtains its retained lease while temporary staging is still charged.
        let outcome = CollectionOutcome::from_data(context, data)?;
        drop(staging);
        Ok(outcome)
    }
}
fn invalid(reason: &str) -> DriverError {
    DriverError::ConfigurationError(format!("CIP collection: {reason}"))
}
