//! Bounded native Read planning, physical alias projection and complete coverage.

use super::OpcUaHandle;
use crate::{
    types::{OpcUaDevice, OpcUaPoint},
    value_codec::{NativeValue, OpcUaCodec, ScalarProjection},
};
use chrono::Utc;
use futures::{stream::FuturesUnordered, StreamExt};
use ng_gateway_models::value::NGValue;
use ng_gateway_sdk::{
    collection::{output::CollectionOutput, CollectionContext, CollectionOutcome},
    error::{DriverError, DriverResult},
    southward::{CollectItem, RuntimePoint},
};
use opcua_client::{services::Read, UARequest};
use opcua_types::{constants::MAX_ARRAY_LENGTH, NodeId, ReadValueId, TimestampsToReturn};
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
        let mut output = CollectionOutput::new(
            &context,
            items
                .iter()
                .map(|(device, _)| (device.id(), device.device_name())),
            0,
        )?;
        let output = context
            .run(async {
                if items.is_empty() {
                    return Err(DriverError::ValidationError(
                        "collect_data called with empty items".to_string(),
                    ));
                }

                let session = self.load_session()?;
                let mut points: Vec<ReadGroup> = Vec::new();
                let mut nodes_to_read = Vec::new();
                let mut node_slots: HashMap<NodeId, usize> = HashMap::new();

                for (dev_any, points_any) in items.iter() {
                    let dev = dev_any.downcast_ref::<OpcUaDevice>().ok_or(
                        DriverError::ConfigurationError(
                            "RuntimeDevice is not OpcUaDevice for OpcUaHandle".to_string(),
                        ),
                    )?;

                    if dev.channel_id != self.inner.id {
                        return Err(DriverError::ConfigurationError("OPC UA collection device belongs to another channel".into()));
                    }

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
                        if p.device_id != dev.id {
                            return Err(DriverError::ConfigurationError("OPC UA collection point belongs to another device".into()));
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
                    return Ok(output);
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
                        let session = session.clone();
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
                            let response = response.map(|response| response.results);
                            let Some(values) = response.as_ref() else {
                                last_err = Some(DriverError::ExecutionError("OPC UA Read omitted results".into()));
                                continue;
                            };
                            if values.len() != requested {
                                last_err = Some(DriverError::ExecutionError("OPC UA Read result count differs from request".into()));
                                continue;
                            }
                            any_success = true;
                            self.reset_timeout_counter();
                            response.map(Option::unwrap_or_default)
                        }
                        Err(error) if error.status() == opcua_types::StatusCode::BadTooManyOperations && requested > 1 => {
                            // Part 4 defines this as an unprocessed service request.
                            // Split only that rejected interval; successful reads are
                            // never replayed and every retry keeps the original deadline.
                            let reduced = requested / 2;
                            let _ = self.read_chunk_size.try_update(Ordering::AcqRel, Ordering::Acquire, |current| {
                                Some(if current == 0 { reduced as u64 } else { current.min(reduced as u64) })
                            });
                            pending.push_front(range);
                            continue;
                        }
                        Err(error) => {
                            if error.status() == opcua_types::StatusCode::BadTimeout {
                                self.record_timeout_and_maybe_reconnect();
                            }
                            let error = DriverError::ExecutionError(format!("OPC UA Read failed: {error}"));
                            tracing::warn!(%error, "OPC UA chunk read failed; preserving complete coverage");
                            last_err = Some(error);
                            continue;
                        }
                    };
                    let start = range.start;
                    let end = range.end;
                    let points_chunk = &points[start..end];
                    for (group, dv) in points_chunk.iter().zip(values.iter()) {
                        let native = if dv.status.is_some_and(|status| status.is_bad()) {
                            Ok(None)
                        } else {
                            dv.value.as_ref().map(NativeValue::try_from).transpose()
                                .and_then(|value| value.map(|value| value.prepare(
                                    std::iter::once(&group.first).chain(&group.aliases)
                                        .map(|point| point.wire_data_type())
                                )).transpose())
                        };
                        let invalid = native.is_err();
                        let project = |output: &mut CollectionOutput, wire: Option<&NGValue>| {
                            for point in std::iter::once(&group.first).chain(&group.aliases) {
                                output.project(point.id, OpcUaCodec::sample_heap_bytes()?, |expected| {
                                    let value = if invalid {
                                        Err(DriverError::ValidationError(
                                            "OPC UA native value cannot be represented".into(),
                                        ))
                                    } else {
                                        wire.map(|value| NGValue::try_from(ScalarProjection {
                                            value,
                                            wire: point.wire_data_type(),
                                            logical: point.logical_data_type(),
                                            transform: point.transform(),
                                        })).transpose()
                                    };
                                    Ok(Some(OpcUaCodec::point_sample(
                                        point.id,
                                        Arc::clone(&expected.point_key),
                                        value,
                                        dv,
                                        received_at,
                                    )))
                                })?;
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
