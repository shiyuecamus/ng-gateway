//! Bounded native Read planning, physical alias projection and complete coverage.

use super::OpcUaHandle;
use crate::{
    commissioning::observation::{Signal, SignalView},
    types::{OpcUaDevice, OpcUaPoint},
    value_codec::{NativeValue, OpcUaCodec, ScalarProjection},
};
use chrono::Utc;
use futures::{stream::FuturesUnordered, StreamExt};
use ng_gateway_models::{
    collection::CollectionPlanCacheKey, commissioning::Acquisition, value::NGValue,
};
use ng_gateway_sdk::{
    admission::{ByteBudget, ByteLease},
    collection::{
        compiled::CompiledProtocolPlan, output::CollectionOutput, CollectionContext,
        CollectionOutcome,
    },
    error::{DriverError, DriverResult},
    southward::{CollectItem, RuntimePoint},
};
use opcua_client::{services::Read, UARequest};
use opcua_types::{
    constants::MAX_ARRAY_LENGTH, Identifier, NodeId, ReadValueId, StatusCode, TimestampsToReturn,
};
use std::{
    collections::{HashMap, VecDeque},
    iter, mem,
    ops::Range,
    sync::{atomic::Ordering, Arc},
    time::Instant,
};
use tokio::time::Duration as TokioDuration;

/// One native Read operation serves every configured alias before chunking.
#[derive(Debug)]
struct ReadGroup {
    /// The first point needs no extra allocation on the unique-node path.
    first: Arc<OpcUaPoint>,
    /// Additional logical projections sharing that exact native observation.
    aliases: Box<[Arc<OpcUaPoint>]>,
}

/// Precompiled immutable OPC UA Read plan bound to one active session's namespace map
/// and effective `MaxNodesPerRead` chunk limit.
#[derive(Debug)]
struct CompiledOpcUaPlan {
    cache_key: CollectionPlanCacheKey,
    devices: Box<[(i32, Arc<str>)]>,
    groups: Box<[ReadGroup]>,
    nodes_to_read: Box<[ReadValueId]>,
    chunks: Box<[Range<usize>]>,
    lease: ByteLease,
}

impl CompiledProtocolPlan for CompiledOpcUaPlan {
    fn cache_key(&self) -> CollectionPlanCacheKey {
        self.cache_key
    }

    fn retained_bytes(&self) -> usize {
        self.lease.bytes()
    }
}

/// Estimate heap bytes retained by one resolved `NodeId`.
fn node_id_heap_bytes(node: &NodeId) -> usize {
    match &node.identifier {
        Identifier::Numeric(_) | Identifier::Guid(_) => 0,
        Identifier::String(text) => text.as_ref().len(),
        Identifier::ByteString(bytes) => bytes.value.as_ref().map_or(0, Vec::len),
    }
}

impl OpcUaHandle {
    pub(super) fn compile_plan(
        &self,
        items: &[CollectItem],
        plan_key: CollectionPlanCacheKey,
        budget: &ByteBudget,
    ) -> DriverResult<Arc<dyn CompiledProtocolPlan>> {
        if items.is_empty() {
            return Err(DriverError::ValidationError(
                "compile_collection_plan called with empty items".to_string(),
            ));
        }

        let session = self.load_session()?;
        let count = items
            .iter()
            .try_fold(0usize, |total, (_, points)| total.checked_add(points.len()))
            .ok_or(DriverError::DataAdmission)?;
        // Preallocate the group index. At 7/8 maximum load, twice the next power
        // of two covers every bucket including one control byte and the SIMD tail.
        let buckets = count
            .max(4)
            .checked_next_power_of_two()
            .and_then(|v| v.checked_mul(2))
            .ok_or(DriverError::DataAdmission)?;
        let table_bytes = buckets
            .saturating_mul(mem::size_of::<(NodeId, usize)>() + 1)
            .saturating_add(32);
        let device_bytes = items
            .len()
            .saturating_mul(mem::size_of::<(i32, Arc<str>)>());
        let plan_bytes = mem::size_of::<CompiledOpcUaPlan>() + 2 * mem::size_of::<usize>();
        let mut retained = plan_bytes.saturating_add(device_bytes);
        // Includes old and new storage while compacting vectors. Alias vectors
        // can temporarily own both the old and the doubled allocation on growth.
        let working_per_point = 2
            * (mem::size_of::<ReadGroup>()
                + mem::size_of::<ReadValueId>()
                + mem::size_of::<Range<usize>>())
            + mem::size_of::<(Arc<OpcUaPoint>, Vec<Arc<OpcUaPoint>>)>()
            + 6 * mem::size_of::<Arc<OpcUaPoint>>();
        let mut lease = budget
            .reserve(
                retained
                    .saturating_add(table_bytes)
                    .saturating_add(count.saturating_mul(working_per_point)),
            )
            .ok_or(DriverError::DataAdmission)?;
        let mut devices = Vec::with_capacity(items.len());
        let mut raw_groups: Vec<(Arc<OpcUaPoint>, Vec<Arc<OpcUaPoint>>)> =
            Vec::with_capacity(count);
        let mut nodes_to_read = Vec::with_capacity(count);
        let mut node_slots = HashMap::<NodeId, usize>::with_capacity(count);
        {
            let context = session.encoding_context().read();
            let namespaces = context.namespaces();

            for (dev_any, points_any) in items {
                let dev = dev_any.downcast_ref::<OpcUaDevice>().ok_or(
                    DriverError::ConfigurationError(
                        "RuntimeDevice is not OpcUaDevice for OpcUaHandle".to_string(),
                    ),
                )?;

                if dev.channel_id != self.inner.id {
                    return Err(DriverError::ConfigurationError(
                        "OPC UA collection device belongs to another channel".into(),
                    ));
                }

                let name_bytes = (dev.device_name.len() + 2 * mem::size_of::<usize>())
                    .next_multiple_of(mem::align_of::<usize>());
                if !lease.grow(name_bytes) {
                    return Err(DriverError::DataAdmission);
                }
                retained += name_bytes;
                let dev_name: Arc<str> = Arc::from(dev.device_name.as_str());
                devices.push((dev.id, dev_name));

                for p_any in points_any.iter() {
                    let p = Arc::clone(p_any)
                        .downcast_arc::<OpcUaPoint>()
                        .map_err(|_| {
                            DriverError::ConfigurationError("RuntimePoint is not OpcUaPoint".into())
                        })?;
                    if !p.readable() {
                        continue;
                    }
                    if p.device_id != dev.id {
                        return Err(DriverError::ConfigurationError(
                            "OPC UA collection point belongs to another device".into(),
                        ));
                    }
                    let before = lease.bytes();
                    let id_bytes = p.node_id.identifier_bytes();
                    if !lease.grow(id_bytes) {
                        return Err(DriverError::DataAdmission);
                    }
                    let id = p.node_id.resolve(namespaces)?;
                    if let Some(&slot) = node_slots.get(&id) {
                        retained = retained.saturating_add(mem::size_of::<Arc<OpcUaPoint>>());
                        raw_groups[slot].1.push(p);
                        drop(id);
                        lease.shrink_to(before);
                    } else {
                        retained = retained
                            .saturating_add(mem::size_of::<ReadGroup>())
                            .saturating_add(mem::size_of::<ReadValueId>())
                            .saturating_add(node_id_heap_bytes(&id));
                        if !lease.grow(id_bytes) {
                            return Err(DriverError::DataAdmission);
                        }
                        node_slots.insert(id.clone(), raw_groups.len());
                        raw_groups.push((p, Vec::new()));
                        nodes_to_read.push(ReadValueId::new_value(id));
                    }
                }
            }
        }

        drop(node_slots);
        let max_read_nodes_per_call = match self.read_chunk_size.load(Ordering::Acquire) {
            0 => MAX_ARRAY_LENGTH.max(1),
            n => (n as usize).max(1),
        };
        let chunks = (0..nodes_to_read.len())
            .step_by(max_read_nodes_per_call)
            .map(|start| {
                start
                    ..start
                        .saturating_add(max_read_nodes_per_call)
                        .min(nodes_to_read.len())
            })
            .collect::<Vec<_>>();
        retained =
            retained.saturating_add(chunks.len().saturating_mul(mem::size_of::<Range<usize>>()));

        let groups = raw_groups
            .into_iter()
            .map(|(first, aliases)| ReadGroup {
                first,
                aliases: aliases.into_boxed_slice(),
            })
            .collect::<Vec<_>>();

        let devices = devices.into_boxed_slice();
        let groups = groups.into_boxed_slice();
        let nodes_to_read = nodes_to_read.into_boxed_slice();
        let chunks = chunks.into_boxed_slice();
        if !lease.shrink_to(retained) {
            return Err(DriverError::DataAdmission);
        }

        Ok(Arc::new(CompiledOpcUaPlan {
            cache_key: plan_key,
            devices,
            groups,
            nodes_to_read,
            chunks,
            lease,
        }))
    }

    pub(super) async fn execute_plan(
        &self,
        plan: &Arc<dyn CompiledProtocolPlan>,
        context: CollectionContext,
    ) -> DriverResult<CollectionOutcome> {
        let compiled = plan.downcast_ref::<CompiledOpcUaPlan>().ok_or_else(|| {
            DriverError::ConfigurationError("Unexpected compiled OPC UA collection plan".into())
        })?;
        let local_deadline = Instant::now()
            .checked_add(TokioDuration::from_millis(
                self.inner.connection_policy.read_timeout_ms.max(1),
            ))
            .ok_or_else(|| {
                DriverError::ConfigurationError(
                    "OPC UA Read timeout exceeds the monotonic clock range".into(),
                )
            })?;
        let context = context.with_deadline(local_deadline);
        let mut output = CollectionOutput::new(
            &context,
            compiled
                .devices
                .iter()
                .map(|(id, name)| (*id, name.as_ref())),
            0,
        )?;
        let output = context
            .run(async {
                if compiled.nodes_to_read.is_empty() {
                    return Ok(output);
                }

                let session = self.load_session()?;
                let max_read_nodes_per_call = match self.read_chunk_size.load(Ordering::Acquire) {
                    0 => MAX_ARRAY_LENGTH.max(1),
                    n => (n as usize).max(1),
                };

                let deadline = context.deadline();

                let mut pending: VecDeque<Range<usize>> = compiled.chunks.iter().cloned().collect();
                let mut reads = FuturesUnordered::new();
                let mut any_success = false;
                let mut last_err: Option<DriverError> = None;

                while !pending.is_empty() || !reads.is_empty() {
                    // Construct owned native requests only inside this finite window.
                    // Decode/project each reply before admitting a replacement future.
                    while reads.len() < self.inner.config.max_concurrent_reads {
                        let Some(mut range) = pending.pop_front() else {
                            break;
                        };
                        context.remaining()?;
                        let learned = self.read_chunk_size.load(Ordering::Acquire);
                        let limit = if learned == 0 {
                            max_read_nodes_per_call
                        } else {
                            learned as usize
                        };
                        if range.len() > limit {
                            let remainder = range.start + limit..range.end;
                            range.end = remainder.start;
                            pending.push_front(remainder);
                        }
                        let session = session.clone();
                        let nodes = &compiled.nodes_to_read[range.clone()];
                        reads.push(async move {
                            let response = Read::new(&session)
                                .nodes_to_read(nodes.to_vec())
                                .timestamps_to_return(TimestampsToReturn::Both)
                                .max_age(0.0)
                                .deadline(deadline)
                                .send(session.channel())
                                .await;
                            (range, response, Utc::now())
                        });
                    }
                    let Some((range, response, received_at)) = reads.next().await else {
                        break;
                    };
                    let requested = range.len();
                    let values = match response {
                        Ok(response) => {
                            let response = response.map(|response| response.results);
                            let Some(values) = response.as_ref() else {
                                last_err = Some(DriverError::ExecutionError(
                                    "OPC UA Read omitted results".into(),
                                ));
                                continue;
                            };
                            if values.len() != requested {
                                last_err = Some(DriverError::ExecutionError(
                                    "OPC UA Read result count differs from request".into(),
                                ));
                                continue;
                            }
                            any_success = true;
                            self.reset_timeout_counter();
                            response.map(Option::unwrap_or_default)
                        }
                        Err(error)
                            if error.status() == StatusCode::BadTooManyOperations
                                && requested > 1 =>
                        {
                            // Part 4 defines this as an unprocessed service request.
                            // Split only that rejected interval; successful reads are
                            // never replayed and every retry keeps the original deadline.
                            let reduced = requested / 2;
                            self.reduce_read_chunk_size(reduced);
                            pending.push_front(range);
                            continue;
                        }
                        Err(error) => {
                            if error.status() == StatusCode::BadTimeout {
                                self.record_timeout_and_maybe_reconnect();
                            }
                            let error =
                                DriverError::ExecutionError(format!("OPC UA Read failed: {error}"));
                            tracing::warn!(%error, "OPC UA chunk read failed; preserving complete coverage");
                            last_err = Some(error);
                            continue;
                        }
                    };
                    let start = range.start;
                    let end = range.end;
                    let points_chunk = &compiled.groups[start..end];
                    for (group, dv) in points_chunk.iter().zip(values.iter()) {
                        let native = if dv.status.is_some_and(|status| status.is_bad()) {
                            Ok(None)
                        } else {
                            dv.value
                                .as_ref()
                                .map(NativeValue::try_from)
                                .transpose()
                                .and_then(|value| {
                                    value
                                        .map(|value| {
                                            value.prepare(
                                                iter::once(&group.first)
                                                    .chain(group.aliases.iter())
                                                    .map(|point| point.wire_data_type()),
                                            )
                                        })
                                        .transpose()
                                })
                        };
                        let invalid = native.is_err();
                        let project = |output: &mut CollectionOutput, wire: Option<&NGValue>| {
                            for point in iter::once(&group.first).chain(group.aliases.iter()) {
                                output.project(
                                    point.id,
                                    OpcUaCodec::sample_heap_bytes()?,
                                    |expected| {
                                        let value = if invalid {
                                            Err(DriverError::ValidationError(
                                                "OPC UA native value cannot be represented".into(),
                                            ))
                                        } else {
                                            wire.map(|value| {
                                                NGValue::try_from(ScalarProjection {
                                                    value,
                                                    wire: point.wire_data_type(),
                                                    logical: point.logical_data_type(),
                                                    transform: point.transform(),
                                                })
                                            })
                                            .transpose()
                                        };
                                        let sample=OpcUaCodec::point_sample(
                                            point.id,Arc::clone(&expected.point_key),value,dv,received_at);
                                        Signal::offer_batch(&self.observation,[SignalView{point, sample:&sample,acquisition:Acquisition::OpcuaRead}]);
                                        Ok(Some(sample))
                                    },
                                )?;
                            }
                            Ok(())
                        };
                        match native {
                            Ok(Some(value)) => output.with_shared_value(
                                value.heap_bytes()?,
                                || Ok(NGValue::from(value)),
                                |output, wire| project(output, Some(wire)),
                            )?,
                            Ok(None) | Err(_) => project(&mut output, None)?,
                        }
                    }
                }

                // If every chunk failed, propagate the last error.
                if !any_success {
                    return Err(last_err.unwrap_or(DriverError::ExecutionError(
                        "All OPC UA read chunks failed".to_string(),
                    )));
                }

                Ok(output)
            })
            .await?;
        output.finish(Utc::now())
    }
}
