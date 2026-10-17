//! Bounded native Read planning, physical alias projection and complete coverage.

use super::OpcUaHandle;
use crate::{
    types::{OpcUaDevice, OpcUaPoint},
    value_codec::{NativeValue, OpcUaCodec},
};
use chrono::Utc;
use futures::{stream::FuturesUnordered, StreamExt};
use ng_gateway_sdk::{
    collection::{CollectionContext, CollectionOutcome},
    error::{DriverError, DriverResult},
    northward::{buffer::DeviceBuffers, NorthwardData},
    southward::{CollectItem, RuntimePoint},
};
use opcua::types::{constants::MAX_ARRAY_LENGTH, NodeId, ReadValueId, TimestampsToReturn};
use opcua_client::{services::Read, UARequest};
use std::{
    collections::{HashMap, VecDeque},
    sync::{atomic::Ordering, Arc},
    time::Instant,
};
use tokio::time::Duration as TokioDuration;

/// One native Read operation serves every configured alias before chunking.
struct ReadGroup {
    /// The first point needs no extra allocation on the unique-node path.
    first: Arc<OpcUaPoint>,
    /// Additional logical projections sharing that exact native observation.
    aliases: Vec<Arc<OpcUaPoint>>,
}

impl OpcUaHandle {
    pub(super) async fn collect(
        &self,
        items: &[CollectItem],
        context: CollectionContext,
    ) -> DriverResult<CollectionOutcome> {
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
        let data = context
            .run(async {
                if items.is_empty() {
                    return Err(DriverError::ValidationError(
                        "collect_data called with empty items".to_string(),
                    ));
                }

                let session = self.load_session()?;
                let mut buffers = HashMap::with_capacity(items.len());
                let mut points: Vec<ReadGroup> = Vec::new();
                let mut nodes_to_read = Vec::new();
                let mut node_slots: HashMap<NodeId, usize> = HashMap::new();

                for (dev_any, points_any) in items.iter() {
                    let dev = dev_any.downcast_ref::<OpcUaDevice>().ok_or(
                        DriverError::ConfigurationError(
                            "RuntimeDevice is not OpcUaDevice for OpcUaHandle".to_string(),
                        ),
                    )?;

                    buffers
                        .entry(dev.id)
                        .or_insert_with(|| DeviceBuffers::new(dev.device_name.clone()));

                    for p_any in points_any.iter() {
                        let p = Arc::clone(p_any)
                            .downcast_arc::<OpcUaPoint>()
                            .map_err(|_| {
                                DriverError::ConfigurationError(
                                    "RuntimePoint is not OpcUaPoint".into(),
                                )
                            })?;
                        if !p.readable() {
                            continue;
                        }
                        let id = p
                            .node_id
                            .resolve(session.encoding_context().read().namespaces())?;
                        if let Some(&slot) = node_slots.get(&id) {
                            points[slot].aliases.push(p);
                        } else {
                            node_slots.insert(id.clone(), points.len());
                            points.push(ReadGroup {
                                first: p,
                                aliases: Vec::new(),
                            });
                            nodes_to_read.push(ReadValueId::new_value(id));
                        }
                    }
                }

                if nodes_to_read.is_empty() {
                    return Ok(Vec::new());
                }

                let max_read_nodes_per_call = match self.read_chunk_size.load(Ordering::Acquire) {
                    0 => MAX_ARRAY_LENGTH.max(1),
                    n => (n as usize).max(1),
                };

                let deadline = context.deadline();

                let mut pending = (0..nodes_to_read.len())
                    .step_by(max_read_nodes_per_call)
                    .map(|start| start..start.saturating_add(max_read_nodes_per_call).min(nodes_to_read.len()))
                    .collect::<VecDeque<_>>();
                let mut reads = FuturesUnordered::new();
                let mut any_success = false;
                let mut last_err: Option<DriverError> = None;

                while !pending.is_empty() || !reads.is_empty() {
                    // Construct owned native requests only inside this finite window.
                    // Decode/project each reply before admitting a replacement future.
                    while reads.len() < self.inner.config.max_concurrent_reads {
                        let Some(mut range) = pending.pop_front() else { break; };
                        context.remaining()?;
                        let learned = self.read_chunk_size.load(Ordering::Acquire);
                        let limit = if learned == 0 { max_read_nodes_per_call } else { learned as usize };
                        if range.len() > limit {
                            let remainder = range.start + limit..range.end;
                            range.end = remainder.start;
                            pending.push_front(remainder);
                        }
                        let session = Arc::clone(&session);
                        let nodes = &nodes_to_read[range.clone()];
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
                    let Some((range, response, received_at)) = reads.next().await else { break; };
                    let requested = range.len();
                    let values = match response {
                        Ok(response) => {
                            let Some(values) = response.results else {
                                last_err = Some(DriverError::ExecutionError("OPC UA Read omitted results".into()));
                                continue;
                            };
                            if values.len() != requested {
                                last_err = Some(DriverError::ExecutionError("OPC UA Read result count differs from request".into()));
                                continue;
                            }
                            any_success = true;
                            self.reset_timeout_counter();
                            values
                        }
                        Err(opcua::types::StatusCode::BadTooManyOperations) if requested > 1 => {
                            // Part 4 defines this as an unprocessed service request.
                            // Split only that rejected interval; successful reads are
                            // never replayed and every retry keeps the original deadline.
                            let reduced = requested / 2;
                            let _ = self.read_chunk_size.fetch_update(Ordering::AcqRel, Ordering::Acquire, |current| {
                                Some(if current == 0 { reduced as u64 } else { current.min(reduced as u64) })
                            });
                            pending.push_front(range);
                            continue;
                        }
                        Err(status) => {
                            if status == opcua::types::StatusCode::BadTimeout {
                                self.record_timeout_and_maybe_reconnect();
                            }
                            let error = DriverError::ExecutionError(format!("OPC UA read status: {status}"));
                            tracing::warn!(%error, "OPC UA chunk read failed; preserving complete coverage");
                            last_err = Some(error);
                            continue;
                        }
                    };
                    let start = range.start;
                    let end = range.end;
                    let points_chunk = &points[start..end];
                    for (group, dv) in points_chunk.iter().zip(values.iter()) {
                        let native = dv.value.as_ref().map(NativeValue::try_from).transpose();
                        for p in std::iter::once(&group.first).chain(&group.aliases) {
                            let value = match &native {
                                Ok(Some(native)) => native
                                    .project(
                                        p.wire_data_type(),
                                        p.logical_data_type(),
                                        p.transform(),
                                    )
                                    .map(Some),
                                Ok(None) => Ok(None),
                                Err(_) => Err(DriverError::ValidationError(
                                    "OPC UA native value cannot be represented".into(),
                                )),
                            };
                            let Some(buf) = buffers.get_mut(&p.device_id) else {
                                continue;
                            };
                            buf.push(
                                p.r#type(),
                                OpcUaCodec::point_sample(
                                    p.id,
                                    Arc::<str>::from(p.key.as_str()),
                                    value,
                                    dv,
                                    received_at,
                                ),
                            );
                        }
                    }
                }

                // If every chunk failed, propagate the last error.
                if !any_success {
                    return Err(last_err.unwrap_or(DriverError::ExecutionError(
                        "All OPC UA read chunks failed".to_string(),
                    )));
                }

                let ts = Utc::now();
                let mut device_ids: Vec<i32> = buffers.keys().copied().collect();
                device_ids.sort_unstable();
                let mut out: Vec<NorthwardData> = Vec::with_capacity(device_ids.len() * 2);
                for device_id in device_ids {
                    let Some(buf) = buffers.remove(&device_id) else {
                        continue;
                    };
                    out.extend(buf.into_northward(device_id, ts));
                }
                Ok(out)
            })
            .await?;
        CollectionOutcome::from_data(&context, data)
    }
}
