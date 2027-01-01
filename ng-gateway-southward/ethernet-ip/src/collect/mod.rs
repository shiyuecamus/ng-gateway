//! Original collection planning, complete alias projection and owned native reads.
use tokio::time;
mod plan;

use self::plan::Plan;
use crate::{
    handle::EthernetIpHandle,
    operation::Input,
    pool::EipSessionPool,
    value_codec::{NativeValue, ScalarProjection},
};
use chrono::{DateTime, Utc};
use futures::future::{poll_fn, BoxFuture};
use ng_gateway_models::{
    collection::CollectionPlanCacheKey,
    sample::PointSample,
    value::{data_type::DataType, NGValue},
};
use ng_gateway_sdk::{
    admission::ByteBudget,
    collection::{
        compiled::CompiledProtocolPlan, output::CollectionOutput, plan::CollectionPlan,
        CollectionContext, CollectionOutcome,
    },
    error::{DriverError, DriverResult},
    southward::{CollectItem, RuntimePoint},
};
use rust_ethernet_ip::{
    client::{ReadObservation, ReadTarget},
    error::EtherNetIpError,
    BatchConfig, EipClient,
};
use std::{
    alloc::Layout,
    borrow::Cow,
    mem,
    ops::Range,
    sync::Arc,
    task::Poll,
    time::{Duration, Instant},
};

/// Completed native values stay under the enclosing collection work owner.
struct ReadResult {
    range: Range<usize>,
    values: Vec<ReadObservation>,
}

/// A fixed bounded slot owns an explicitly measured boxed future.
struct ReadSlot<'a> {
    future: Option<BoxFuture<'a, DriverResult<ReadResult>>>,
}

impl EthernetIpHandle {
    pub(crate) fn compile_plan(
        &self,
        items: &[CollectItem],
        expected: &CollectionPlan,
        plan_key: CollectionPlanCacheKey,
        budget: &ByteBudget,
    ) -> DriverResult<Arc<dyn CompiledProtocolPlan>> {
        let plan = Plan::new(
            items,
            expected,
            plan_key,
            self.inner.id,
            self.inner.config.max_points,
            self.inner.config.max_pending_bytes,
            budget,
        )?;
        Ok(Arc::new(plan))
    }

    pub(crate) async fn execute_plan(
        &self,
        plan: &Arc<dyn CompiledProtocolPlan>,
        context: CollectionContext,
    ) -> DriverResult<CollectionOutcome> {
        let planning = plan
            .downcast_ref::<Plan>()
            .ok_or_else(|| invalid("unexpected compiled EtherNet/IP collection plan"))?;
        let deadline = Instant::now()
            .checked_add(Duration::from_millis(self.inner.config.timeout))
            .ok_or_else(|| invalid("collection deadline overflow"))?;
        let context = context.with_deadline(deadline);
        context.run(self.read_and_project(planning, &context)).await
    }

    /// Own one bounded native work scope, preserving original cancellation and retirement proof.
    async fn read_batch(
        &self,
        pool: Arc<EipSessionPool>,
        context: &CollectionContext,
        planning: &Plan,
        batch: Range<usize>,
        value_bytes: usize,
    ) -> DriverResult<ReadResult> {
        let slot = pool.pick()?;
        let mut lease = tokio::select! {
            biased;
            _ = pool.cancellation.cancelled() => return Err(DriverError::ServiceUnavailable),
            result = time::timeout_at(context.deadline().into(), slot.client.lock()) =>
                result.map_err(|_| DriverError::Timeout(Duration::ZERO))?,
        };
        context.remaining()?;
        pool.check()?;
        let operation = Input {
            deadline: context.deadline(),
            response_bytes: self.inner.config.max_response_bytes,
            request: context.cancellation().clone(),
            session: pool.cancellation.clone(),
        }
        .try_into()?;
        let mut targets = Vec::new();
        targets
            .try_reserve_exact(batch.len())
            .map_err(|_| invalid("native target descriptor capacity unavailable"))?;
        for index in batch.clone() {
            targets.push(planning.target(index, value_bytes)?);
        }
        let mut client = lease.take().ok_or_else(|| {
            pool.retire();
            DriverError::ServiceUnavailable
        })?;
        if let Err(error) = client.set_operation(operation) {
            // No new I/O was entered; retain the original usable slot on local refusal.
            if client.is_quiescent() && pool.check().is_ok() {
                *lease = Some(client);
            } else {
                pool.retire();
            }
            return Err(invalid(&error.to_string()));
        }
        let retirement = pool.cancellation.clone().drop_guard();
        client.configure_batch_operations(BatchConfig {
            max_operations_per_packet: usize::from(self.inner.config.batch_size),
            max_packet_size: 504,
            packet_timeout_ms: self.inner.config.timeout,
            continue_on_error: false,
            optimize_packet_packing: false,
        });
        match client.read_typed_batch(&targets).await {
            Ok(values) => {
                context.remaining()?;
                if pool.check().is_ok() {
                    client
                        .finish_operation()
                        .map_err(|error| invalid(&error.to_string()))?;
                    *lease = Some(client);
                    drop(retirement.disarm());
                }
                Ok(ReadResult {
                    range: batch,
                    values,
                })
            }
            Err(error) => {
                if matches!(&error, EtherNetIpError::MetadataCapacity { .. })
                    && client.is_quiescent()
                    && pool.check().is_ok()
                    && context.remaining().is_ok()
                {
                    client
                        .finish_operation()
                        .map_err(|error| invalid(&error.to_string()))?;
                    *lease = Some(client);
                    drop(retirement.disarm());
                    return Err(DriverError::ResourceExhausted {
                        resource: error.to_string(),
                    });
                }
                pool.retire();
                Err(DriverError::SessionError(error.to_string()))
            }
        }
    }

    /// Keep the original collection capability across planning, I/O and projection.
    async fn read_and_project(
        &self,
        planning: &Plan,
        context: &CollectionContext,
    ) -> DriverResult<CollectionOutcome> {
        let mut output = CollectionOutput::new(
            context,
            planning
                .devices
                .iter()
                .map(|(id, name)| (*id, name.as_ref())),
            0,
        )?;
        let pool = self.load_pool()?;
        let profile = self.inner.config.value_codec()?;
        let count = planning.groups.len();
        let batch_size = usize::from(self.inner.config.batch_size);
        let batch_count = count.div_ceil(batch_size);
        let parallel = pool.len().min(batch_count);
        let value_bytes = self.inner.config.max_variable_bytes;
        let first_range = 0..count.min(batch_size);
        let first = self.read_batch(
            Arc::clone(&pool),
            context,
            planning,
            first_range,
            value_bytes,
        );
        let future_bytes = Layout::for_value(&first)
            .size()
            .checked_mul(parallel)
            .ok_or_else(|| invalid("native futures overflow"))?;
        let result_bytes = EipClient::typed_read_storage_bytes(count)
            .map_err(|error| invalid(&error.to_string()))?;
        let target_bytes = Layout::array::<ReadTarget<'_>>(count)
            .map_err(|_| invalid("native target descriptors overflow"))?
            .size();
        let payload_bytes = (0..count).try_fold(0usize, |sum, index| {
            let target = planning.target(index, value_bytes)?;
            let bytes = (if target.binary { target.value_bytes } else { 0 })
                .checked_add(if target.text {
                    profile.max_decoded_bytes()
                } else {
                    0
                })
                .and_then(|bytes| {
                    bytes.checked_add(2 * usize::from(u8::MAX) * mem::size_of::<u16>() + 512)
                })
                .ok_or_else(|| invalid("native payload bound overflow"))?;
            sum.checked_add(bytes)
                .ok_or_else(|| invalid("native result payload overflow"))
        })?;
        let active_payload =
            (0..count).try_fold(0usize, |maximum, index| -> DriverResult<usize> {
                Ok(maximum.max(planning.target(index, value_bytes)?.value_bytes))
            })?;
        // Typed receive borrows the native CPF frame. Only one fragment accumulator per slot
        // can resize; its old and replacement buffers coexist with that one response frame.
        let exchange_bytes = active_payload
            .checked_mul(2)
            .and_then(|bytes| bytes.checked_add(self.inner.config.max_response_bytes))
            .and_then(|bytes| bytes.checked_add(504 * 4))
            .and_then(|bytes| bytes.checked_mul(parallel))
            .ok_or_else(|| invalid("native exchange capacity overflow"))?;
        let slots = Layout::array::<ReadSlot<'_>>(parallel)
            .map_err(|_| invalid("native slots overflow"))?
            .size();
        let working = [
            result_bytes,
            target_bytes,
            payload_bytes,
            exchange_bytes,
            future_bytes,
            slots,
        ]
        .into_iter()
        .try_fold(0usize, |sum, bytes| {
            sum.checked_add(bytes)
                .ok_or_else(|| invalid("native work overflow"))
        })?;
        if planning
            .bytes()
            .checked_add(working)
            .is_none_or(|bytes| bytes > self.inner.config.max_pending_bytes)
        {
            return Err(DriverError::ResourceExhausted {
                resource: "CIP physical native work".into(),
            });
        }
        let _native =
            self.staging
                .reserve(working)
                .ok_or_else(|| DriverError::ResourceExhausted {
                    resource: "shared CIP pending ingress".into(),
                })?;
        let mut batches = (0..count)
            .step_by(batch_size)
            .map(|start| start..count.min(start + batch_size));
        let _first_consumed = batches.next();
        let mut reads = Vec::new();
        reads
            .try_reserve_exact(parallel)
            .map_err(|_| invalid("native slot allocation failed"))?;
        if reads.capacity() != parallel {
            return Err(invalid("native slot capacity contract changed"));
        }
        reads.push(ReadSlot {
            future: Some(Box::pin(first)),
        });
        for batch in batches.by_ref().take(parallel - 1) {
            reads.push(ReadSlot {
                future: Some(Box::pin(self.read_batch(
                    Arc::clone(&pool),
                    context,
                    planning,
                    batch,
                    value_bytes,
                ))),
            });
        }
        let mut cursor = 0usize;
        while let Some((slot, result)) = poll_fn(|cx| {
            let mut active = false;
            for offset in 0..reads.len() {
                let index = (cursor + offset) % reads.len();
                let Some(future) = reads[index].future.as_mut() else {
                    continue;
                };
                active = true;
                if let Poll::Ready(result) = future.as_mut().poll(cx) {
                    reads[index].future = None;
                    cursor = (index + 1) % reads.len();
                    return Poll::Ready(Some((index, result)));
                }
            }
            if active {
                Poll::Pending
            } else {
                Poll::Ready(None)
            }
        })
        .await
        {
            let ReadResult {
                range: batch,
                values,
            } = result?;
            if let Some(next) = batches.next() {
                reads[slot].future = Some(Box::pin(self.read_batch(
                    Arc::clone(&pool),
                    context,
                    planning,
                    next,
                    value_bytes,
                )));
            }
            if values.len() != batch.len() {
                pool.retire();
                return Err(invalid("native read coverage mismatch"));
            }
            for (index, result) in batch.zip(values) {
                let group = &planning.groups[index];
                let aliases = &planning.points[group.aliases.clone()];
                let primary = match result.value {
                    Ok(value) => Some((value, false)),
                    Err(error) => {
                        tracing::warn!(tag=aliases[0].point.target.address.name(),%error,"Native scalar leaf unavailable; host coverage records missing points");
                        None
                    }
                };
                let secondary = result.binary.map(|value| (value, true));
                let separate_binary = secondary.is_some();
                for (value, binary_only) in [primary, secondary].into_iter().flatten() {
                    let received = DateTime::<Utc>::from(
                        result
                            .received_at
                            .ok_or_else(|| invalid("native value has no actual receive time"))?,
                    );
                    let raw = match NativeValue::try_from(&value) {
                        Ok(raw) => raw,
                        Err(error) => {
                            tracing::warn!(tag=aliases[0].point.target.address.name(),%error,"Native scalar is not an admitted host value");
                            continue;
                        }
                    };
                    let heap_bytes = raw.heap_bytes()?;
                    output.with_shared_value(heap_bytes, || Ok(NGValue::from(raw)), |output, wire| {
                for alias in aliases {
                    let point = &alias.point;
                    if (point.wire_data_type() == DataType::Binary) != binary_only && separate_binary { continue; }
                    context.remaining()?;
                    match point.target.address.project(&value, result.wire_type) {
                        Ok(Cow::Borrowed(_)) => output.project_at(alias.ordinal,point.id, 0, |expected| {
                            let value = match NGValue::try_from(ScalarProjection {
                                value: wire, wire: point.wire_data_type(), logical: point.logical_data_type(), transform: &point.transform,
                            }) {
                                Ok(value) => value,
                                Err(error) => { tracing::warn!(point_id=point.id,%error,"CIP scalar projection rejected; host coverage records missing point"); return Ok(None); }
                            };
                            Ok(Some(PointSample::observed(point.id, Arc::clone(&expected.point_key), value, received)))
                        })?,
                        Ok(Cow::Owned(selected)) => {
                            let prepared = match NativeValue::try_from(&selected) {
                                Ok(prepared) => prepared,
                                Err(error) => { tracing::warn!(point_id=point.id,%error,"CIP selected value rejected"); continue; }
                            };
                            let heap_bytes = prepared.heap_bytes()?;
                            output.project_at(alias.ordinal,point.id, heap_bytes, |expected| {
                                let material = NGValue::from(prepared);
                                let value = match NGValue::try_from(ScalarProjection {
                                    value: &material, wire: point.wire_data_type(), logical: point.logical_data_type(), transform: &point.transform,
                                }) {
                                    Ok(value) => value,
                                    Err(error) => { tracing::warn!(point_id=point.id,%error,"CIP selected projection rejected"); return Ok(None); }
                                };
                                Ok(Some(PointSample::observed(point.id, Arc::clone(&expected.point_key), value, received)))
                            })?;
                        }
                        Err(error) => {
                            tracing::warn!(point_id=point.id,%error,"CIP scalar projection rejected; host coverage records missing point")
                        }
                    }
                }
                Ok(())
                })?;
                }
            }
        }
        context.remaining()?;
        pool.check()?;
        output.finish(Utc::now())
    }
}
fn invalid(reason: &str) -> DriverError {
    DriverError::ConfigurationError(format!("CIP collection: {reason}"))
}
