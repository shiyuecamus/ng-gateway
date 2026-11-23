use super::{
    EipClient, ReadObservation, ReadTarget,
    controller::{Revision, SymbolicModel},
    selection::{AddressKind, TagSelection},
};
use crate::batch::{BatchConfig, BatchError, BatchOperation, BatchResult};
use crate::protocol::cip::{CipResponse, MultipleServiceReplies};
use crate::protocol::{Decode, values};
use crate::types::PlcValue;
use std::{borrow::Cow, ops::RangeInclusive, time::SystemTime};
use tokio::time::Instant;

#[derive(Clone)]
struct PreparedBatchOperation {
    operation: BatchOperation,
    service_request: Vec<u8>,
    array_classification: Option<PreparedArrayClassification>,
}

#[derive(Clone)]
struct PreparedArrayClassification {
    array_path: String,
    is_packed_bool: bool,
    generation: u64,
}

impl EipClient {
    /// Fixed owned array storage for one typed read admission and its ordered output.
    /// Packet/path buffers, value payloads, metadata and allocator internals are separate.
    pub fn typed_read_storage_bytes(count: usize) -> crate::error::Result<usize> {
        let per_target = 2 * std::mem::size_of::<PreparedBatchOperation>()
            + std::mem::size_of::<ReadTarget<'_>>()
            + std::mem::size_of::<usize>()
            + std::mem::size_of::<Option<BatchError>>()
            + std::mem::size_of::<Option<ReadObservation>>()
            + std::mem::size_of::<ReadObservation>()
            + std::mem::size_of::<&[u8]>()
            + std::mem::size_of::<Vec<u8>>();
        count.checked_mul(per_target).ok_or_else(|| {
            crate::error::EtherNetIpError::Protocol("Typed read storage overflow".into())
        })
    }

    /// Read one already bounded physical batch without changing the configured storage contract.
    /// This path never retries schema drift and preserves leaf status before value conversion.
    pub async fn read_typed_batch(
        &mut self,
        targets: &[ReadTarget<'_>],
    ) -> crate::error::Result<Vec<ReadObservation>> {
        if targets.is_empty()
            || targets.len() > self.batch_config.max_operations_per_packet
            || targets.len() > usize::from(u16::MAX)
        {
            return Err(crate::error::EtherNetIpError::Protocol(
                "Typed read batch exceeds original service count".into(),
            ));
        }
        if let Some(operation) = self.operation.as_ref() {
            operation.check()?;
        }
        self.validate_controller_admission()?;
        let mut generation = self.schema_generation();
        let mut prepared = Vec::with_capacity(targets.len());
        for target in targets {
            if target.accepted_types.is_empty()
                || target.accepted_types.len() > 16
                || target.value_bytes == 0
            {
                return Err(crate::error::EtherNetIpError::Protocol(
                    "Typed read has no original storage contract".into(),
                ));
            }
            // Physical coordinates and accepted storage are already declared by the caller.
            // Do not probe/reclassify an explicit scalar or packed-BOOL address here.
            let logical = crate::TagPath::parse(target.tag_name)?;
            let selection = TagSelection::try_from((&logical, AddressKind::Atomic))?;
            selection.validate_read_capacity()?;
            if selection.bit().is_some() {
                return Err(crate::error::EtherNetIpError::Protocol(
                    "Typed read requires physical storage; logical bits belong to the caller"
                        .into(),
                ));
            }
            let path = selection.path().to_vec();
            let operation = BatchOperation::Read {
                tag_name: selection.name().to_owned(),
            };
            let request = crate::protocol::cip::CipRequest::new(
                crate::protocol::cip::READ_TAG,
                path,
                1u16.to_le_bytes().to_vec(),
            );
            let mut bytes = bytes::BytesMut::new();
            request.encode(&mut bytes)?;
            let service_request = bytes.to_vec();
            let array_classification = None;
            if self.schema_generation() != generation {
                return Err(crate::error::EtherNetIpError::Protocol(
                    "Native schema changed during typed read preparation".into(),
                ));
            }
            prepared.push(PreparedBatchOperation {
                operation,
                service_request,
                array_classification,
            });
        }
        // Reuse the original per-target index workspace; sorting borrows packet
        // bytes and avoids a second owned path set or quadratic duplicate scans.
        let mut indices = (0..prepared.len()).collect::<Vec<_>>();
        indices.sort_unstable_by(|first, second| {
            prepared[*first]
                .service_request
                .cmp(&prepared[*second].service_request)
        });
        if indices
            .windows(2)
            .any(|pair| prepared[pair[0]].service_request == prepared[pair[1]].service_request)
        {
            return Err(crate::error::EtherNetIpError::Protocol(
                "Typed read batch contains duplicate physical paths".into(),
            ));
        }
        indices.clear();
        let limit = if self.batch_config.max_packet_size == 0 {
            usize::from(u16::MAX) - 16
        } else {
            self.batch_config.max_packet_size
        };
        let revision_owner = std::sync::Arc::clone(&self.metadata_revision);
        let mut metadata_revision = if self.controller.is_some() {
            let operation = self.operation.as_ref().ok_or_else(|| {
                crate::error::EtherNetIpError::Protocol(
                    "Typed cache access lost original operation".into(),
                )
            })?;
            Some(
                operation
                    .run(async { Ok(revision_owner.lock().await) })
                    .await?,
            )
        } else {
            None
        };
        if self.schema_generation() != generation {
            return Err(crate::error::EtherNetIpError::Protocol(
                "Schema changed while waiting for typed metadata owner".into(),
            ));
        }
        let mut observations = std::iter::repeat_with(|| None)
            .take(targets.len())
            .collect::<Vec<_>>();
        let mut text_failures = std::iter::repeat_with(|| None)
            .take(targets.len())
            .collect::<Vec<_>>();
        let mut active_targets = Vec::with_capacity(targets.len());
        let mut active_prepared = Vec::with_capacity(targets.len());
        for (index, (mut target, prepared)) in targets.iter().copied().zip(prepared).enumerate() {
            let path = &prepared.service_request[2..prepared.service_request.len() - 2];
            let mut refusal = self.preflight_typed_read(target, path, generation)?;
            if target.text
                && target.binary
                && refusal.as_ref().is_some_and(|result| {
                    result.wire_type == Some(0x02A0)
                        && matches!(&result.value, Err(BatchError::ResponseCapacity { .. }))
                })
            {
                text_failures[index] = refusal.take().and_then(|result| result.value.err());
                target.text = false;
                refusal = self.preflight_typed_read(target, path, generation)?;
            }
            if let Some(refusal) = refusal {
                observations[index] = Some(refusal);
            } else {
                indices.push(index);
                active_targets.push(target);
                active_prepared.push(prepared);
            }
        }
        let mut prepared = active_prepared;
        let variable_targets = active_targets.iter().any(|target| target.text);
        let shared_structure = active_targets
            .iter()
            .any(|target| target.text && target.binary && target.accepted_types.contains(&0x02A0));
        // Only live metadata-dependent observations acquire controller revision work.
        // A fresh variable probe precedes its first vendor-model qualification.
        let guard_revision = !prepared.is_empty()
            && self
                .controller
                .is_some_and(|admission| admission.policy.model == SymbolicModel::Logix)
            && (shared_structure
                || (variable_targets
                    && metadata_revision
                        .as_ref()
                        .is_some_and(|owner| owner.is_some())));
        let mut revision = if guard_revision {
            self.controller_snapshot().await?
        } else {
            None
        };
        if self.schema_generation() != generation {
            return Err(crate::error::EtherNetIpError::Protocol(
                "Schema changed during typed revision guard".into(),
            ));
        }
        if let Some(owner) = metadata_revision.as_mut()
            && guard_revision
            && **owner != revision
        {
            self.refresh_schema().await;
            generation = self.schema_generation();
            **owner = revision;
        }
        if self.schema_generation() != generation {
            return Err(crate::error::EtherNetIpError::Protocol(
                "Schema changed before typed read writer".into(),
            ));
        }
        let mut discovered = false;
        for (index, (target, operation)) in
            active_targets.iter().copied().zip(&prepared).enumerate()
        {
            let path = &operation.service_request[2..operation.service_request.len() - 2];
            if !target.text || target.binary || self.cached_wire_type(path)?.is_some() {
                continue;
            }
            discovered = true;
            let refusal = match self
                .admit_unknown_typed_read(
                    target,
                    &operation.service_request,
                    generation,
                    &mut revision,
                )
                .await
            {
                Ok(refusal) => refusal,
                Err(error @ crate::error::EtherNetIpError::MetadataCapacity { .. }) => {
                    return Err(error);
                }
                Err(error) => {
                    let mut failure_response = None;
                    let value = self.typed_leaf_failure(error, &mut failure_response)?;
                    Some(ReadObservation {
                        wire_type: None,
                        response: None,
                        failure_response,
                        value,
                        binary: None,
                        received_at: None,
                        schema_generation: generation,
                    })
                }
            };
            if let Some(refusal) = refusal {
                observations[indices[index]] = Some(refusal);
            }
        }
        if self.schema_generation() != generation {
            return Err(crate::error::EtherNetIpError::Protocol(
                "Schema changed during typed metadata admission".into(),
            ));
        }
        if let Some(owner) = metadata_revision.as_mut()
            && revision.is_some()
        {
            **owner = revision;
        }
        // Keep every original slot, and remove all refused requests before packing.
        let mut active = 0usize;
        prepared.retain(|_| {
            let keep = observations[indices[active]].is_none();
            active += 1;
            keep
        });
        let mut active = 0usize;
        active_targets.retain(|_| {
            let keep = observations[indices[active]].is_none();
            active += 1;
            keep
        });
        indices.retain(|index| observations[*index].is_none());
        let structured_values = active_targets.iter().zip(&prepared).try_fold(
            false,
            |seen, (target, operation)| -> crate::error::Result<bool> {
                let path = &operation.service_request[2..operation.service_request.len() - 2];
                Ok(seen
                    || (target.text
                        && ((target.binary && target.accepted_types.contains(&0x02A0))
                            || self.cached_text_layout(path)?.is_some())))
            },
        )?;
        if discovered && structured_values {
            self.require_controller_snapshot(revision).await?;
        }
        let publish_guard = structured_values && revision.is_some();
        let mut start = 0usize;
        while start < prepared.len() {
            if prepared[start].service_request.len() > limit {
                return Err(crate::error::EtherNetIpError::Protocol(
                    "One typed read path exceeds original packet capacity".into(),
                ));
            }
            let max_operations = if self
                .controller
                .is_some_and(|admission| admission.policy.model == SymbolicModel::Counted)
            {
                1
            } else {
                self.batch_config.max_operations_per_packet
            };
            let end = start
                + ReadTarget::packet_prefix(
                    prepared[start..].iter().zip(&active_targets[start..]).map(
                        |(operation, target)| {
                            let path =
                                &operation.service_request[2..operation.service_request.len() - 2];
                            let cached = if target.text || target.binary {
                                self.cached_text_layout(path)?
                            } else {
                                None
                            };
                            let bounds = if let Some(layout) = cached {
                                4..=layout.payload_bytes()?
                            } else if let Some(kind) = if target.text || target.binary {
                                self.cached_wire_type(path)?
                            } else {
                                None
                            } {
                                ReadTarget {
                                    accepted_types: std::slice::from_ref(&kind),
                                    ..*target
                                }
                                .reply_payload_bounds()?
                            } else {
                                target.reply_payload_bounds()?
                            };
                            Ok((operation.service_request.len(), bounds))
                        },
                    ),
                    max_operations,
                    limit,
                    self.operation
                        .as_ref()
                        .map_or(usize::from(u16::MAX), |operation| {
                            operation.response_bytes()
                        }),
                    16 + if self.messaging_mode == Some(super::MessagingMode::DirectCip) {
                        0
                    } else {
                        4
                    },
                )?;
            let group = &prepared[start..end];
            let group_targets = &active_targets[start..end];
            let request = if group.len() == 1 {
                group[0].service_request.clone()
            } else {
                self.build_multiple_service_packet(group)?
            };
            let response = self.send_cip_request(&request).await?;
            let received_at = SystemTime::now();
            if self.schema_generation() != generation {
                return Err(crate::error::EtherNetIpError::Protocol(
                    "Native schema changed during typed read flight".into(),
                ));
            }
            let data = self.borrowed_cip_response(&response, request[0] | 0x80)?;
            let leaves: Vec<&[u8]> = if group.len() == 1 {
                vec![data]
            } else {
                MultipleServiceReplies::new(data, group.len())?
                    .replies()
                    .collect()
            };

            for (((leaf, target), prepared), original_index) in leaves
                .into_iter()
                .zip(group_targets)
                .zip(group)
                .zip(&indices[start..end])
            {
                let physical_path =
                    &prepared.service_request[2..prepared.service_request.len() - 2];
                let header = leaf.get(..4).ok_or_else(|| {
                    crate::error::EtherNetIpError::Protocol("Truncated typed read status".into())
                })?;
                let body_offset = 4 + usize::from(header[3]) * 2;
                let payload = leaf.get(body_offset..).ok_or_else(|| {
                    crate::error::EtherNetIpError::Protocol(
                        "Truncated typed read additional status".into(),
                    )
                })?;
                if header[0] != 0xCC || header[1] != 0 {
                    return Err(crate::error::EtherNetIpError::Protocol(
                        "Uncorrelated typed read service".into(),
                    ));
                }
                let wire_type = if matches!(header[2], 0 | 6) {
                    let kind = payload.get(..2).ok_or_else(|| {
                        crate::error::EtherNetIpError::Protocol(
                            "Typed read omitted native type word".into(),
                        )
                    })?;
                    Some(u16::from_le_bytes([kind[0], kind[1]]))
                } else {
                    None
                };
                if !matches!(header[2], 0 | 6)
                    || wire_type != Some(0x02A0)
                    || wire_type.is_some_and(|kind| !target.accepted_types.contains(&kind))
                {
                    self.evict_text_layout(physical_path)?;
                }
                let mut leaf_received_at = received_at;
                let mut binary = None;
                let mut failure_response = None;
                let value = if header[2] != 0 && header[2] != 6 {
                    Err(BatchError::CipError {
                        status: header[2],
                        message: self.get_cip_error_message(header[2]),
                    })
                } else if wire_type.is_some_and(|kind| !target.accepted_types.contains(&kind)) {
                    Err(BatchError::DataTypeMismatch {
                        expected: format!("CIP types {:?}", target.accepted_types),
                        actual: format!("CIP type {:?}", wire_type),
                    })
                } else if payload.len() > target.value_bytes {
                    Err(BatchError::SerializationError(
                        "Native value exceeds original receiving capacity".into(),
                    ))
                } else {
                    let raw = if header[2] == 6 {
                        self.read_typed_fragments(
                            target.tag_name,
                            target.value_bytes,
                            wire_type,
                            payload,
                        )
                        .await
                        .map(|(bytes, final_received_at)| {
                            leaf_received_at = final_received_at;
                            Cow::Owned(bytes)
                        })
                    } else {
                        Ok(Cow::Borrowed(payload))
                    };
                    match raw {
                        Err(error) => self.typed_leaf_failure(error, &mut failure_response)?,
                        Ok(raw) if wire_type == Some(0x02A0) && raw.len() < 4 => {
                            Err(BatchError::SerializationError(
                                "Abbreviated structure omitted its handle".into(),
                            ))
                        }
                        Ok(raw) => {
                            if target.binary && matches!(wire_type, Some(0xA0 | 0x02A0)) {
                                binary = Some(PlcValue::Udt(crate::types::UdtData {
                                    symbol_id: 0,
                                    data: raw[2..].to_vec(),
                                }));
                            }
                            if target.text && wire_type == Some(0x02A0) {
                                match self
                                    .decode_qualified_text(
                                        target.tag_name,
                                        physical_path,
                                        &raw,
                                        target.value_bytes,
                                        generation,
                                    )
                                    .await
                                {
                                    Ok(value) => value,
                                    Err(error) => {
                                        self.typed_leaf_failure(error, &mut failure_response)?
                                    }
                                }
                            } else if !target.text
                                && target.binary
                                && matches!(wire_type, Some(0xA0 | 0x02A0))
                            {
                                binary.take().ok_or_else(|| {
                                    BatchError::Other("Missing native binary projection".into())
                                })
                            } else {
                                self.decode_type_prefixed_value(&raw).map_err(|error| {
                                    BatchError::SerializationError(error.to_string())
                                })
                            }
                        }
                    }
                };
                let value = if value.is_ok() && matches!(wire_type, Some(0xD0 | 0xDA | 0xCE)) {
                    if let Some(kind) = wire_type {
                        match self.retain_wire_type(physical_path, kind, generation) {
                            Ok(()) => value,
                            Err(error) => self.typed_leaf_failure(error, &mut failure_response)?,
                        }
                    } else {
                        value
                    }
                } else {
                    value
                };
                // Status is retained independently of the already consumed value payload.
                let status_bytes = leaf.get(..body_offset).ok_or_else(|| {
                    crate::error::EtherNetIpError::Protocol("Truncated typed status".into())
                })?;
                let reply = CipResponse::decode(&mut &*status_bytes)?;
                if self.schema_generation() != generation {
                    return Err(crate::error::EtherNetIpError::Protocol(
                        "Native schema changed before typed read publication".into(),
                    ));
                }
                observations[*original_index] = Some(ReadObservation {
                    wire_type,
                    response: Some(reply),
                    failure_response,
                    value,
                    binary,
                    received_at: Some(leaf_received_at),
                    schema_generation: generation,
                });
            }
            start = end;
        }
        if publish_guard {
            self.require_controller_snapshot(revision).await?;
        }
        if let Some(operation) = self.operation.as_ref() {
            operation.check()?;
        }
        observations
            .into_iter()
            .zip(text_failures)
            .map(|(value, text_failure)| {
                let mut value = value.ok_or_else(|| {
                    crate::error::EtherNetIpError::Protocol(
                        "Typed read result coverage incomplete".into(),
                    )
                })?;
                if let Some(error) = text_failure {
                    if let Ok(binary @ PlcValue::Udt(_)) = value.value {
                        value.binary = Some(binary);
                    }
                    value.value = Err(error);
                }
                Ok(value)
            })
            .collect()
    }

    /// Resolve one unknown variable shape using metadata work; its probe is never a value.
    async fn admit_unknown_typed_read(
        &mut self,
        target: ReadTarget<'_>,
        request: &[u8],
        generation: u64,
        revision: &mut Option<Revision>,
    ) -> crate::error::Result<Option<ReadObservation>> {
        if self.schema_generation() != generation {
            return Err(crate::error::EtherNetIpError::Protocol(
                "Stale typed metadata admission".into(),
            ));
        }
        let logical = crate::TagPath::parse(target.tag_name)?;
        let selection = super::selection::TagSelection::try_from((
            &logical,
            super::selection::AddressKind::Atomic,
        ))?;
        let path = &request[2..request.len() - 2];
        if self
            .controller
            .is_some_and(|a| a.policy.model == SymbolicModel::Logix)
            && revision.is_some()
        {
            match self.resolve_read_layout(&selection, generation).await? {
                super::qualified::ReadLayout::Structured(attributes, capacity) => {
                    self.retain_text_layout(
                        path,
                        super::qualified::TextLayout {
                            generation,
                            attributes,
                            capacity,
                        },
                    )?;
                }
                super::qualified::ReadLayout::Scalar(kind) => {
                    self.retain_wire_type(path, kind, generation)?
                }
            }
            return self.preflight_typed_read(target, path, generation);
        }
        let response = self.send_metadata_request(request).await?;
        let received_at = SystemTime::now();
        let leaf = self.borrowed_cip_response(&response, request[0] | 0x80)?;
        let header = leaf.get(..4).ok_or_else(|| {
            crate::error::EtherNetIpError::Protocol("Truncated datatype probe".into())
        })?;
        let body_offset = 4 + 2 * usize::from(header[3]);
        let payload = leaf.get(body_offset..).ok_or_else(|| {
            crate::error::EtherNetIpError::Protocol("Truncated datatype probe status".into())
        })?;
        if header[0] != 0xCC || header[1] != 0 || self.schema_generation() != generation {
            return Err(crate::error::EtherNetIpError::Protocol(
                "Uncorrelated or stale datatype probe".into(),
            ));
        }
        let wire_type = if matches!(header[2], 0 | 6) {
            let bytes = payload.get(..2).ok_or_else(|| {
                crate::error::EtherNetIpError::Protocol("Datatype probe omitted type".into())
            })?;
            Some(u16::from_le_bytes([bytes[0], bytes[1]]))
        } else {
            None
        };
        if wire_type == Some(0x02A0) && payload.len() < 4 {
            return Err(crate::error::EtherNetIpError::Protocol(
                "Datatype probe omitted structure handle".into(),
            ));
        }
        let refused = if !matches!(header[2], 0 | 6) {
            Some(BatchError::CipError {
                status: header[2],
                message: self.get_cip_error_message(header[2]),
            })
        } else if wire_type.is_some_and(|kind| !target.accepted_types.contains(&kind)) {
            Some(BatchError::DataTypeMismatch {
                expected: format!("CIP types {:?}", target.accepted_types),
                actual: format!("CIP type {:?}", wire_type),
            })
        } else {
            None
        };
        if let Some(error) = refused {
            return Ok(Some(ReadObservation {
                wire_type,
                response: Some(CipResponse::decode(&mut &leaf[..body_offset])?),
                failure_response: None,
                value: Err(error),
                binary: None,
                received_at: Some(received_at),
                schema_generation: generation,
            }));
        }
        let probe_handle = payload
            .get(2..4)
            .map(|bytes| u16::from_le_bytes([bytes[0], bytes[1]]));
        drop(response);
        let path = &request[2..request.len() - 2];
        let kind = wire_type.ok_or_else(|| {
            crate::error::EtherNetIpError::Protocol("Probe has no native kind".into())
        })?;
        if kind == 0x02A0 {
            let admission = self.controller.ok_or_else(|| {
                crate::error::EtherNetIpError::Protocol(
                    "Structured datatype probe requires engineered controller admission".into(),
                )
            })?;
            if admission.policy.model != SymbolicModel::Logix {
                return Ok(Some(ReadObservation {
                    wire_type,
                    response: None,
                    failure_response: None,
                    value: Err(BatchError::Other(
                        "Counted model does not admit Logix Template metadata".into(),
                    )),
                    binary: None,
                    received_at: None,
                    schema_generation: generation,
                }));
            }
            if revision.is_none() {
                *revision = self.controller_snapshot().await?;
            }
            if self.schema_generation() != generation {
                return Err(crate::error::EtherNetIpError::Protocol(
                    "Schema changed during datatype model guard".into(),
                ));
            }
            let (attributes, capacity) =
                match self.resolve_read_layout(&selection, generation).await? {
                    super::qualified::ReadLayout::Structured(attributes, capacity) => {
                        (attributes, capacity)
                    }
                    super::qualified::ReadLayout::Scalar(_) => {
                        return Err(crate::error::EtherNetIpError::Protocol(
                            "Probe structure has atomic metadata".into(),
                        ));
                    }
                };
            if probe_handle != Some(attributes.structure_handle) {
                self.clear_qualified_metadata();
                return Err(crate::error::EtherNetIpError::Protocol(
                    "Probe handle differs from qualified Template".into(),
                ));
            }
            self.retain_text_layout(
                path,
                super::qualified::TextLayout {
                    generation,
                    attributes,
                    capacity,
                },
            )?;
        } else {
            self.retain_wire_type(path, kind, generation)?;
        }
        self.preflight_typed_read(target, path, generation)
    }

    /// Refuse known storage before guard/data I/O without inventing a wire reply.
    fn preflight_typed_read(
        &self,
        target: ReadTarget<'_>,
        path: &[u8],
        generation: u64,
    ) -> crate::error::Result<Option<ReadObservation>> {
        if let Some(operation) = self.operation.as_ref() {
            operation.check()?;
        }
        let layout = if target.text || target.binary {
            self.cached_text_layout(path)?
        } else {
            None
        };
        let wire_type = if target.text || target.binary {
            self.cached_wire_type(path)?
        } else {
            None
        };
        let mismatch = wire_type.filter(|kind| !target.accepted_types.contains(kind));
        let error = if let Some(actual) = mismatch {
            Some(BatchError::DataTypeMismatch {
                expected: format!("CIP types {:?}", target.accepted_types),
                actual: format!("CIP type {actual}"),
            })
        } else {
            let payload = match layout {
                Some(layout) if target.text => layout.payload_bytes()?,
                Some(_) | None => match wire_type {
                    Some(kind) => *ReadTarget {
                        accepted_types: std::slice::from_ref(&kind),
                        ..target
                    }
                    .reply_payload_bounds()?
                    .start(),
                    None => *target.reply_payload_bounds()?.start(),
                },
            };
            let minimum_body_bytes = (16usize
                + 4
                + if self.messaging_mode == Some(super::MessagingMode::DirectCip) {
                    0
                } else {
                    4
                })
            .checked_add(payload)
            .ok_or_else(|| {
                crate::error::EtherNetIpError::Protocol("Typed reply capacity overflow".into())
            })?;
            let limit = self
                .operation
                .as_ref()
                .map_or(usize::from(u16::MAX), |op| op.response_bytes());
            (minimum_body_bytes > limit).then_some(BatchError::ResponseCapacity {
                minimum_body_bytes,
                limit,
            })
        };
        Ok(error.map(|error| ReadObservation {
            wire_type,
            response: None,
            failure_response: None,
            value: Err(error),
            binary: None,
            received_at: None,
            schema_generation: generation,
        }))
    }

    /// A complete local/leaf refusal may retain its connection; incomplete I/O or
    /// revoked original authority terminates the whole native operation.
    fn typed_leaf_failure(
        &self,
        error: crate::error::EtherNetIpError,
        failure_response: &mut Option<CipResponse>,
    ) -> crate::error::Result<std::result::Result<PlcValue, BatchError>> {
        if let Some(operation) = self.operation.as_ref() {
            operation.check()?;
        }
        if !self.is_quiescent()
            || matches!(
                &error,
                crate::error::EtherNetIpError::Io(_)
                    | crate::error::EtherNetIpError::Timeout(_)
                    | crate::error::EtherNetIpError::Connection(_)
                    | crate::error::EtherNetIpError::ConnectionLost(_)
            )
        {
            return Err(error);
        }
        Ok(Err(match error {
            crate::error::EtherNetIpError::RemoteReply(mut reply) => {
                let status = reply.status;
                drop(std::mem::take(&mut reply.data));
                *failure_response = Some(reply);
                BatchError::CipError {
                    status,
                    message: self.get_cip_error_message(status),
                }
            }
            other => BatchError::SerializationError(other.to_string()),
        }))
    }

    async fn read_typed_fragments(
        &self,
        name: &str,
        limit: usize,
        expected: Option<u16>,
        initial: &[u8],
    ) -> crate::error::Result<(Vec<u8>, SystemTime)> {
        let generation = self.schema_generation();
        let prefix = if initial.starts_with(&[0xA0, 2]) {
            4
        } else {
            2
        };
        let head = initial.get(..prefix).ok_or_else(|| {
            crate::error::EtherNetIpError::Protocol(
                "Initial partial read omitted descriptor".into(),
            )
        })?;
        if initial.len() < prefix || initial.len() > limit {
            return Err(crate::error::EtherNetIpError::Protocol(
                "Invalid initial partial read capacity/progress".into(),
            ));
        }
        let mut bytes = initial.to_vec();
        let descriptor = head.to_vec();
        loop {
            if self.schema_generation() != generation {
                return Err(crate::error::EtherNetIpError::Protocol(
                    "Schema changed before typed fragment".into(),
                ));
            }
            let offset =
                u32::try_from(bytes.len().saturating_sub(descriptor.len())).map_err(|_| {
                    crate::error::EtherNetIpError::Protocol("Typed fragment offset overflow".into())
                })?;
            let request = self.build_read_fragmented_request(name, 1, offset)?;
            let response = self.send_cip_request(&request).await?;
            let received_at = SystemTime::now();
            let data = self.borrowed_cip_response(&response, 0xD2)?;
            if data.len() < 4 || data[0] != 0xD2 || data[1] != 0 {
                return Err(crate::error::EtherNetIpError::Protocol(
                    "Uncorrelated typed fragment".into(),
                ));
            }
            let start = 4 + usize::from(data[3]) * 2;
            let payload = data.get(start..).ok_or_else(|| {
                crate::error::EtherNetIpError::Protocol("Truncated fragment status".into())
            })?;
            if !matches!(data[2], 0 | 6) {
                return Err(crate::error::EtherNetIpError::RemoteReply(
                    CipResponse::decode(&mut &*data)?,
                ));
            }
            let kind = payload
                .get(..2)
                .map(|raw| u16::from_le_bytes([raw[0], raw[1]]))
                .ok_or_else(|| {
                    crate::error::EtherNetIpError::Protocol("Fragment omitted type".into())
                })?;
            let prefix = if kind == 0x02A0 { 4 } else { 2 };
            let head = payload.get(..prefix).ok_or_else(|| {
                crate::error::EtherNetIpError::Protocol("Fragment omitted descriptor".into())
            })?;
            if expected.is_some_and(|expected| expected != kind)
                || (!descriptor.is_empty() && descriptor != head)
            {
                return Err(crate::error::EtherNetIpError::Protocol(
                    "Typed fragment changed original descriptor".into(),
                ));
            }
            let chunk = &payload[prefix..];
            if chunk.is_empty() {
                return Err(crate::error::EtherNetIpError::Protocol(
                    "Typed fragment made no progress".into(),
                ));
            }
            let next = bytes
                .len()
                .checked_add(chunk.len())
                .and_then(|size| size.checked_add(if descriptor.is_empty() { prefix } else { 0 }))
                .filter(|size| *size <= limit)
                .ok_or_else(|| {
                    crate::error::EtherNetIpError::Protocol(
                        "Typed fragment exceeds original aggregate capacity".into(),
                    )
                })?;
            bytes.try_reserve_exact(next - bytes.len()).map_err(|_| {
                crate::error::EtherNetIpError::Protocol(
                    "Typed fragment capacity unavailable".into(),
                )
            })?;
            bytes.extend_from_slice(chunk);
            if self.schema_generation() != generation {
                return Err(crate::error::EtherNetIpError::Protocol(
                    "Schema changed during typed fragment".into(),
                ));
            }
            if data[2] == 0 {
                return Ok((bytes, received_at));
            }
        }
    }

    async fn decode_qualified_text(
        &mut self,
        name: &str,
        physical_path: &[u8],
        raw: &[u8],
        limit: usize,
        generation: u64,
    ) -> crate::error::Result<std::result::Result<PlcValue, BatchError>> {
        let admission = self.controller.ok_or_else(|| {
            crate::error::EtherNetIpError::Protocol(
                "Structured STRING read requires engineered controller admission".into(),
            )
        })?;
        if admission.policy.model != super::controller::SymbolicModel::Logix {
            return Err(crate::error::EtherNetIpError::Unsupported {
                api: "structured STRING read",
                reason: "Counted model does not admit Logix Template metadata",
            });
        }
        if self.schema_generation() != generation {
            return Err(crate::error::EtherNetIpError::Protocol(
                "Stale qualified text flight".into(),
            ));
        }
        let cached = self.cached_text_layout(physical_path)?;
        let (attributes, capacity) = if let Some(layout) = cached {
            (layout.attributes, layout.capacity)
        } else {
            let logical = crate::TagPath::parse(name)?;
            let target = super::selection::TagSelection::try_from((
                &logical,
                super::selection::AddressKind::Atomic,
            ))?;
            match self.resolve_read_layout(&target, generation).await? {
                super::qualified::ReadLayout::Structured(attributes, capacity) => {
                    (attributes, capacity)
                }
                super::qualified::ReadLayout::Scalar(_) => {
                    return Err(crate::error::EtherNetIpError::Protocol(
                        "Observed structure has atomic metadata".into(),
                    ));
                }
            }
        };
        let required = (attributes.structure_size_bytes as usize)
            .checked_add(4)
            .filter(|size| *size <= limit)
            .ok_or_else(|| {
                crate::error::EtherNetIpError::Protocol(
                    "Qualified STRING exceeds original receiving capacity".into(),
                )
            })?;
        if raw.len() != required
            || raw.get(..2) != Some(&[0xA0, 2])
            || raw.get(2..4) != Some(&attributes.structure_handle.to_le_bytes())
        {
            self.clear_qualified_metadata();
            return Err(crate::error::EtherNetIpError::Protocol(
                "Structured STRING reply differs from actual qualified Template".into(),
            ));
        }
        if cached.is_none() {
            self.retain_text_layout(
                physical_path,
                super::qualified::TextLayout {
                    generation,
                    attributes,
                    capacity,
                },
            )?;
        }
        if let Some(refusal) = self.preflight_typed_read(
            ReadTarget {
                tag_name: name,
                accepted_types: &[0x02A0],
                value_bytes: limit,
                text: true,
                binary: false,
            },
            physical_path,
            generation,
        )? {
            return Ok(refusal.value);
        }
        let length = usize::try_from(i32::from_le_bytes([raw[4], raw[5], raw[6], raw[7]]))
            .ok()
            .filter(|length| *length <= capacity)
            .ok_or_else(|| {
                crate::error::EtherNetIpError::Protocol(
                    "Structured STRING LEN exceeds actual DATA capacity".into(),
                )
            })?;
        let codec = self.value_codec.ok_or_else(|| {
            crate::error::EtherNetIpError::Protocol("Structured STRING lacks native codec".into())
        })?;
        Ok(Ok(PlcValue::String(
            codec.decode_text(&raw[8..8 + length])?,
        )))
    }

    // =========================================================================
    // BATCH OPERATIONS IMPLEMENTATION
    // =========================================================================

    /// Executes a batch of read and write operations
    ///
    /// This is the main entry point for batch operations. It takes a slice of
    /// `BatchOperation` items and executes them efficiently by grouping them
    /// into optimal CIP packets based on the current `BatchConfig`.
    ///
    /// # Arguments
    ///
    /// * `operations` - A slice of operations to execute
    ///
    /// # Returns
    ///
    /// A vector of [`BatchResult`] items, one per executed operation.
    ///
    /// When `optimize_packet_packing` is enabled, operations may be regrouped
    /// by type for execution, so result order is not guaranteed to match the
    /// original mixed-operation input order. Use [`BatchResult::operation`] to
    /// correlate each result.
    ///
    /// # Performance
    ///
    /// Batch execution primarily reduces round trips by combining multiple
    /// operations into fewer requests. Observed throughput varies significantly
    /// between simulator and real hardware, and also depends on packet sizing,
    /// controller model, route path, and tag mix.
    ///
    /// # Examples
    ///
    /// ```rust,no_run
    /// use rust_ethernet_ip::{EipClient, BatchOperation, PlcValue};
    ///
    /// #[tokio::main]
    /// async fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    ///     let mut client = EipClient::connect("192.168.1.100:44818").await?;
    ///
    ///     let operations = vec![
    ///         BatchOperation::Read { tag_name: "Motor1_Speed".to_string() },
    ///         BatchOperation::Read { tag_name: "Motor2_Speed".to_string() },
    ///         BatchOperation::Write {
    ///             tag_name: "SetPoint".to_string(),
    ///             value: PlcValue::Dint(1500)
    ///         },
    ///     ];
    ///
    ///     let results = client.execute_batch(&operations).await?;
    ///
    ///     for result in results {
    ///         match result.result {
    ///             Ok(Some(value)) => println!("Read value: {:?}", value),
    ///             Ok(None) => println!("Write successful"),
    ///             Err(e) => println!("Operation failed: {}", e),
    ///         }
    ///     }
    ///
    ///     Ok(())
    /// }
    /// ```
    pub async fn execute_batch(
        &mut self,
        operations: &[BatchOperation],
    ) -> crate::error::Result<Vec<BatchResult>> {
        if operations.is_empty() {
            return Ok(Vec::new());
        }

        let start_time = Instant::now();
        tracing::debug!(
            "[BATCH] Starting batch execution with {} operations",
            operations.len()
        );

        // Group operations based on configuration
        let operation_groups = if self.batch_config.optimize_packet_packing {
            self.optimize_operation_groups(operations).await?
        } else {
            self.sequential_operation_groups(operations).await?
        };

        let mut all_results = Vec::with_capacity(operations.len());

        // Execute each group
        for (group_index, group) in operation_groups.iter().enumerate() {
            tracing::debug!(
                "[BATCH] Processing group {} with {} operations",
                group_index + 1,
                group.len()
            );

            match self.execute_operation_group(group).await {
                Ok(mut group_results) => {
                    all_results.append(&mut group_results);
                }
                Err(e) => {
                    if !self.batch_config.continue_on_error {
                        return Err(e);
                    }

                    // Create error results for this group
                    for op in group {
                        let error_result = BatchResult {
                            operation: op.operation.clone(),
                            result: Err(BatchError::NetworkError(e.to_string())),
                            execution_time_us: 0,
                        };
                        all_results.push(error_result);
                    }
                }
            }
        }

        let total_time = start_time.elapsed();
        tracing::info!(
            "[BATCH] Completed batch execution in {:?} - {} operations processed",
            total_time,
            all_results.len()
        );

        Ok(all_results)
    }

    /// Reads multiple tags in a single batch operation
    ///
    /// This is a convenience method for read-only batch operations.
    /// It's optimized for reading many tags at once.
    ///
    /// # Arguments
    ///
    /// * `tag_names` - A slice of tag names to read
    ///
    /// # Returns
    ///
    /// A vector of tuples containing `(tag_name, result)` pairs
    ///
    /// # Examples
    ///
    /// ```rust,no_run
    /// use rust_ethernet_ip::EipClient;
    ///
    /// #[tokio::main]
    /// async fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    ///     let mut client = EipClient::connect("192.168.1.100:44818").await?;
    ///
    ///     let tags = ["Motor1_Speed", "Motor2_Speed", "Temperature", "Pressure"];
    ///     let results = client.read_tags_batch(&tags).await?;
    ///
    ///     for (tag_name, result) in results {
    ///         match result {
    ///             Ok(value) => println!("{}: {:?}", tag_name, value),
    ///             Err(e) => println!("{}: Error - {}", tag_name, e),
    ///         }
    ///     }
    ///
    ///     Ok(())
    /// }
    /// ```
    pub async fn read_tags_batch(
        &mut self,
        tag_names: &[&str],
    ) -> crate::error::Result<Vec<(String, std::result::Result<PlcValue, BatchError>)>> {
        let operations: Vec<BatchOperation> = tag_names
            .iter()
            .map(|&name| BatchOperation::Read {
                tag_name: name.to_string(),
            })
            .collect();

        let results = self.execute_batch(&operations).await?;

        Ok(results
            .into_iter()
            .map(|result| {
                let tag_name = match &result.operation {
                    BatchOperation::Read { tag_name } => tag_name.clone(),
                    BatchOperation::Write { tag_name, .. } => {
                        return (
                            tag_name.clone(),
                            Err(BatchError::Other(
                                "Internal batch error: write result returned from read-only helper"
                                    .to_string(),
                            )),
                        );
                    }
                };

                let value_result = match result.result {
                    Ok(Some(value)) => Ok(value),
                    Ok(None) => Err(BatchError::Other(
                        "Unexpected None result for read operation".to_string(),
                    )),
                    Err(e) => Err(e),
                };

                (tag_name, value_result)
            })
            .collect())
    }

    /// Writes multiple tag values in a single batch operation
    ///
    /// This is a convenience method for write-only batch operations.
    /// It's optimized for writing many values at once.
    ///
    /// # Arguments
    ///
    /// * `tag_values` - A slice of `(tag_name, value)` tuples to write
    ///
    /// # Returns
    ///
    /// A vector of tuples containing `(tag_name, result)` pairs
    ///
    /// # Examples
    ///
    /// ```rust,no_run
    /// use rust_ethernet_ip::{EipClient, PlcValue};
    ///
    /// #[tokio::main]
    /// async fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    ///     let mut client = EipClient::connect("192.168.1.100:44818").await?;
    ///
    ///     let writes = vec![
    ///         ("SetPoint1", PlcValue::Bool(true)),
    ///         ("SetPoint2", PlcValue::Dint(2000)),
    ///         ("EnableFlag", PlcValue::Bool(true)),
    ///     ];
    ///
    ///     let results = client.write_tags_batch(&writes).await?;
    ///
    ///     for (tag_name, result) in results {
    ///         match result {
    ///             Ok(_) => println!("{}: Write successful", tag_name),
    ///             Err(e) => println!("{}: Write failed - {}", tag_name, e),
    ///         }
    ///     }
    ///
    ///     Ok(())
    /// }
    /// ```
    pub async fn write_tags_batch(
        &mut self,
        tag_values: &[(&str, PlcValue)],
    ) -> crate::error::Result<Vec<(String, std::result::Result<(), BatchError>)>> {
        let operations: Vec<BatchOperation> = tag_values
            .iter()
            .map(|(name, value)| BatchOperation::Write {
                tag_name: name.to_string(),
                value: value.clone(),
            })
            .collect();

        let results = self.execute_batch(&operations).await?;

        Ok(results
            .into_iter()
            .map(|result| {
                let tag_name = match &result.operation {
                    BatchOperation::Write { tag_name, .. } => tag_name.clone(),
                    BatchOperation::Read { tag_name } => {
                        return (
                            tag_name.clone(),
                            Err(BatchError::Other(
                                "Internal batch error: read result returned from write-only helper"
                                    .to_string(),
                            )),
                        );
                    }
                };

                let write_result = match result.result {
                    Ok(None) => Ok(()),
                    Ok(Some(_)) => Err(BatchError::Other(
                        "Unexpected value result for write operation".to_string(),
                    )),
                    Err(e) => Err(e),
                };

                (tag_name, write_result)
            })
            .collect())
    }

    /// Configures batch operation settings
    ///
    /// This method allows fine-tuning of batch operation behavior,
    /// including performance optimizations and error handling.
    ///
    /// # Arguments
    ///
    /// * `config` - The new batch configuration to use
    ///
    /// # Examples
    ///
    /// ```rust,no_run
    /// use rust_ethernet_ip::{EipClient, BatchConfig};
    ///
    /// #[tokio::main]
    /// async fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    ///     let mut client = EipClient::connect("192.168.1.100:44818").await?;
    ///
    ///     let config = BatchConfig {
    ///         max_operations_per_packet: 50,
    ///         max_packet_size: 1500,
    ///         packet_timeout_ms: 5000,
    ///         continue_on_error: false,
    ///         optimize_packet_packing: true,
    ///     };
    ///
    ///     client.configure_batch_operations(config);
    ///
    ///     Ok(())
    /// }
    /// ```
    pub fn configure_batch_operations(&mut self, config: BatchConfig) {
        self.batch_config = config;
        tracing::debug!(
            "[BATCH] Updated batch configuration: max_ops={}, max_size={}, timeout={}ms",
            self.batch_config.max_operations_per_packet,
            self.batch_config.max_packet_size,
            self.batch_config.packet_timeout_ms
        );
    }

    /// Gets current batch operation configuration
    pub fn get_batch_config(&self) -> &BatchConfig {
        &self.batch_config
    }

    // =========================================================================
    // INTERNAL BATCH OPERATION HELPERS
    // =========================================================================

    /// Groups operations optimally for batch processing
    async fn optimize_operation_groups(
        &mut self,
        operations: &[BatchOperation],
    ) -> crate::error::Result<Vec<Vec<PreparedBatchOperation>>> {
        let mut reads = Vec::new();
        let mut writes = Vec::new();

        // Separate reads and writes
        for op in operations {
            match op {
                BatchOperation::Read { .. } => reads.push(op.clone()),
                BatchOperation::Write { .. } => writes.push(op.clone()),
            }
        }

        let mut groups = self.prepare_and_pack_operations(&reads).await?;
        groups.extend(self.prepare_and_pack_operations(&writes).await?);

        Ok(groups)
    }

    /// Groups operations sequentially (preserves order)
    async fn sequential_operation_groups(
        &mut self,
        operations: &[BatchOperation],
    ) -> crate::error::Result<Vec<Vec<PreparedBatchOperation>>> {
        self.prepare_and_pack_operations(operations).await
    }

    async fn prepare_and_pack_operations(
        &mut self,
        operations: &[BatchOperation],
    ) -> crate::error::Result<Vec<Vec<PreparedBatchOperation>>> {
        let mut prepared = Vec::with_capacity(operations.len());
        for operation in operations {
            let (service_request, array_classification) =
                self.build_batch_service_request(operation).await?;
            prepared.push(PreparedBatchOperation {
                operation: operation.clone(),
                service_request,
                array_classification,
            });
        }

        Ok(self.pack_prepared_operations(prepared))
    }

    fn pack_prepared_operations(
        &self,
        operations: Vec<PreparedBatchOperation>,
    ) -> Vec<Vec<PreparedBatchOperation>> {
        let max_operations = self.batch_config.max_operations_per_packet.max(1);
        let max_packet_size = self.batch_config.max_packet_size;
        let mut groups = Vec::new();
        let mut current_group = Vec::new();

        for operation in operations {
            let exceeds_operation_count = current_group.len() >= max_operations;
            let exceeds_packet_size = !current_group.is_empty()
                && max_packet_size > 0
                && self.group_wire_len_with_candidate(&current_group, &operation) > max_packet_size;

            if exceeds_operation_count || exceeds_packet_size {
                groups.push(std::mem::take(&mut current_group));
            }

            current_group.push(operation);
        }

        if !current_group.is_empty() {
            groups.push(current_group);
        }

        groups
    }

    fn group_wire_len_with_candidate(
        &self,
        group: &[PreparedBatchOperation],
        candidate: &PreparedBatchOperation,
    ) -> usize {
        let service_bytes = self.group_service_bytes(group) + candidate.service_request.len();
        let operation_count = group.len() + 1;
        let msp_len = 8 + (operation_count * 2) + service_bytes;

        self.unconnected_send_len_for_embedded(msp_len)
    }

    #[cfg(test)]
    fn group_wire_len(&self, group: &[PreparedBatchOperation]) -> usize {
        let msp_len = 8 + (group.len() * 2) + self.group_service_bytes(group);
        self.unconnected_send_len_for_embedded(msp_len)
    }

    fn group_service_bytes(&self, group: &[PreparedBatchOperation]) -> usize {
        group
            .iter()
            .map(|operation| operation.service_request.len())
            .sum()
    }

    fn unconnected_send_len_for_embedded(&self, embedded_len: usize) -> usize {
        let route_path_len = self
            .route_path_snapshot()
            .map(|route_path| route_path.to_cip_bytes().len())
            .unwrap_or(0);
        let pad_len = embedded_len % 2;

        // Unconnected Send request path/timeout/message-length fields (10 bytes)
        // plus optional pad, route-size/reserved fields (2 bytes), and route path.
        12 + embedded_len + pad_len + route_path_len
    }

    /// Executes a single group of operations as a CIP Multiple Service Packet
    async fn execute_operation_group(
        &mut self,
        operations: &[PreparedBatchOperation],
    ) -> crate::error::Result<Vec<BatchResult>> {
        let start_time = Instant::now();
        let mut results = Vec::with_capacity(operations.len());

        // Build Multiple Service Packet request
        let cip_request = self.build_multiple_service_packet(operations)?;

        // Send request and get response
        let response = self.send_cip_request(&cip_request).await?;

        // Parse response and create results
        let parsed_results = self.parse_multiple_service_response(&response, operations)?;

        let execution_time = start_time.elapsed();

        // Create BatchResult objects
        for (i, operation) in operations.iter().enumerate() {
            let op_execution_time = execution_time.as_micros() as u64 / operations.len() as u64;

            let mut result = if i < parsed_results.len() {
                match &parsed_results[i] {
                    Ok(value) => Ok(value.clone()),
                    Err(e) => Err(e.clone()),
                }
            } else {
                Err(BatchError::Other(
                    "Missing result from response".to_string(),
                ))
            };

            if matches!(operation.operation, BatchOperation::Read { .. })
                && self.prepared_read_needs_schema_recovery(operation, &result)
                && let BatchOperation::Read { tag_name } = &operation.operation
            {
                if let Some(classification) = &operation.array_classification {
                    self.evict_array_type_cache_entry(&classification.array_path);
                }
                self.diagnostic_counters
                    .schema_type_contradictions
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                result = match self.read_tag_once(tag_name).await {
                    Ok(value) => {
                        self.diagnostic_counters
                            .schema_read_recoveries_succeeded
                            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        Ok(Some(value))
                    }
                    Err(error) => {
                        self.diagnostic_counters
                            .schema_read_recoveries_failed
                            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        Err(BatchError::Other(error.to_string()))
                    }
                };
            }

            results.push(BatchResult {
                operation: operation.operation.clone(),
                result,
                execution_time_us: op_execution_time,
            });
        }

        Ok(results)
    }

    /// Builds a CIP Multiple Service Packet request
    fn build_multiple_service_packet(
        &self,
        operations: &[PreparedBatchOperation],
    ) -> crate::error::Result<Vec<u8>> {
        let mut packet = Vec::with_capacity(8 + (operations.len() * 2));

        // Multiple Service Packet service code
        packet.push(0x0A);

        // Request path (2 bytes for class 0x02, instance 1)
        packet.push(0x02); // Path size in words
        packet.push(0x20); // Class segment
        packet.push(0x02); // Class 0x02 (Message Router)
        packet.push(0x24); // Instance segment
        packet.push(0x01); // Instance 1

        // Number of services
        packet.extend_from_slice(&(operations.len() as u16).to_le_bytes());

        // Calculate offset table
        let mut service_requests = Vec::with_capacity(operations.len());
        let mut current_offset = 2 + (operations.len() * 2); // Start after offset table

        for operation in operations {
            service_requests.push(operation.service_request.clone());
        }

        // Add offset table
        for service_request in &service_requests {
            packet.extend_from_slice(&(current_offset as u16).to_le_bytes());
            current_offset += service_request.len();
        }

        // Add service requests
        for service_request in service_requests {
            packet.extend_from_slice(&service_request);
        }

        tracing::trace!(
            "[BATCH] Built Multiple Service Packet ({} bytes, {} services)",
            packet.len(),
            operations.len()
        );

        Ok(packet)
    }

    async fn build_batch_service_request(
        &mut self,
        operation: &BatchOperation,
    ) -> crate::error::Result<(Vec<u8>, Option<PreparedArrayClassification>)> {
        match operation {
            BatchOperation::Read { tag_name } => {
                if let Some((base_name, index)) = self.parse_array_element_access(tag_name) {
                    let generation = self.schema_generation();
                    let is_packed_bool = self.detect_bool_array_path(&base_name).await?;
                    let classification = PreparedArrayClassification {
                        array_path: base_name.clone(),
                        is_packed_bool,
                        generation,
                    };
                    let request = if is_packed_bool {
                        self.build_read_array_request(&base_name, index / 32, 1)
                    } else {
                        self.build_read_request(tag_name)?
                    };
                    return Ok((request, Some(classification)));
                }

                Ok((self.build_read_request(tag_name)?, None))
            }
            BatchOperation::Write { tag_name, value } => {
                if let PlcValue::Bool(bit_value) = value
                    && let Some((base_name, index)) = self.parse_array_element_access(tag_name)
                {
                    let generation = self.schema_generation();
                    let is_packed_bool = self.detect_bool_array_path(&base_name).await?;
                    let mut classification = PreparedArrayClassification {
                        array_path: base_name.clone(),
                        is_packed_bool,
                        generation,
                    };
                    if !is_packed_bool {
                        return Ok((
                            self.build_write_request(tag_name, value)?,
                            Some(classification),
                        ));
                    }
                    let dword_index = index / 32;
                    let bit_index = index % 32;
                    let response = self
                        .send_cip_request(&self.build_read_array_request(
                            &base_name,
                            dword_index,
                            1,
                        ))
                        .await?;
                    let cip_data = self.extract_cip_from_response(&response, 0xCC)?;
                    let mut dword = match self.parse_bool_array_dword_response(&cip_data) {
                        Ok(dword) => dword,
                        Err(error) if Self::is_schema_drift_read_error(&error) => {
                            self.evict_array_type_cache_entry(&base_name);
                            self.diagnostic_counters
                                .schema_type_contradictions
                                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                            let generation = self.schema_generation();
                            let is_packed_bool = self.detect_bool_array_path(&base_name).await?;
                            classification = PreparedArrayClassification {
                                array_path: base_name.clone(),
                                is_packed_bool,
                                generation,
                            };
                            if !is_packed_bool {
                                return Ok((
                                    self.build_write_request(tag_name, value)?,
                                    Some(classification),
                                ));
                            }
                            let retry_response = self
                                .send_cip_request(&self.build_read_array_request(
                                    &base_name,
                                    dword_index,
                                    1,
                                ))
                                .await?;
                            let retry_cip =
                                self.extract_cip_from_response(&retry_response, 0xCC)?;
                            self.parse_bool_array_dword_response(&retry_cip)?
                        }
                        Err(error) => return Err(error),
                    };
                    if *bit_value {
                        dword |= 1u32 << bit_index;
                    } else {
                        dword &= !(1u32 << bit_index);
                    }

                    let request = self.build_write_array_request_with_index(
                        &base_name,
                        dword_index,
                        1,
                        values::BOOL_ARRAY_DWORD,
                        &dword.to_le_bytes(),
                    )?;
                    return Ok((request, Some(classification)));
                }

                Ok((self.build_write_request(tag_name, value)?, None))
            }
        }
    }

    /// Parses a Multiple Service Packet response
    fn parse_multiple_service_response(
        &self,
        response: &[u8],
        operations: &[PreparedBatchOperation],
    ) -> crate::error::Result<Vec<std::result::Result<Option<PlcValue>, BatchError>>> {
        if response.len() < 6 {
            return Err(crate::error::EtherNetIpError::Protocol(
                "Response too short for Multiple Service Packet".to_string(),
            ));
        }

        let mut results = Vec::new();

        tracing::trace!(
            "Raw Multiple Service Response ({} bytes): {:02X?}",
            response.len(),
            response
        );

        // First, extract the CIP data from the EtherNet/IP response
        let cip_data = match self.extract_cip_from_response(response, 0x8A) {
            Ok(data) => data,
            Err(e) => {
                tracing::error!("Failed to extract CIP data: {}", e);
                return Err(e);
            }
        };

        tracing::trace!(
            "Extracted CIP data ({} bytes): {:02X?}",
            cip_data.len(),
            cip_data
        );

        if cip_data.len() < 6 {
            return Err(crate::error::EtherNetIpError::Protocol(
                "CIP data too short for Multiple Service Response".to_string(),
            ));
        }

        // Parse Multiple Service Response header from CIP data:
        // [0] = Service Code (0x8A)
        // [1] = Reserved (0x00)
        // [2] = General Status (0x00 for success)
        // [3] = Additional Status Size (0x00)
        // [4-5] = Number of replies (little endian)

        let service_code = cip_data[0];
        let general_status = cip_data[2];
        let num_replies = u16::from_le_bytes([cip_data[4], cip_data[5]]) as usize;

        tracing::debug!(
            "Multiple Service Response: service=0x{:02X}, status=0x{:02X}, replies={}",
            service_code,
            general_status,
            num_replies
        );

        if general_status != 0x00 {
            return Err(crate::error::EtherNetIpError::Protocol(
                self.describe_multiple_service_error(
                    general_status,
                    &operations
                        .iter()
                        .map(|prepared| prepared.operation.clone())
                        .collect::<Vec<_>>(),
                ),
            ));
        }

        if num_replies != operations.len() {
            return Err(crate::error::EtherNetIpError::Protocol(format!(
                "Reply count mismatch: expected {}, got {}",
                operations.len(),
                num_replies
            )));
        }

        // Read reply offsets (each is 2 bytes, little endian)
        let mut reply_offsets = Vec::new();
        let mut offset = 6; // Skip header

        for _i in 0..num_replies {
            if offset + 2 > cip_data.len() {
                return Err(crate::error::EtherNetIpError::Protocol(
                    "CIP data too short for reply offsets".to_string(),
                ));
            }
            let reply_offset =
                u16::from_le_bytes([cip_data[offset], cip_data[offset + 1]]) as usize;
            reply_offsets.push(reply_offset);
            offset += 2;
        }

        tracing::trace!("Reply offsets: {:?}", reply_offsets);

        // The reply data starts after all the offsets
        let reply_base_offset = 6 + (num_replies * 2);

        tracing::trace!("Reply base offset: {}", reply_base_offset);

        // Parse each reply
        for (i, &reply_offset) in reply_offsets.iter().enumerate() {
            // Reply offset is relative to position 4 (after service code, reserved, status, additional status size)
            let reply_start = 4 + reply_offset;

            if reply_start >= cip_data.len() {
                results.push(Err(BatchError::Other(
                    "Reply offset beyond CIP data".to_string(),
                )));
                continue;
            }

            // Calculate reply end position
            let reply_end = if i + 1 < reply_offsets.len() {
                // Not the last reply - use next reply's offset as boundary
                4 + reply_offsets[i + 1]
            } else {
                // Last reply - goes to end of CIP data
                cip_data.len()
            };

            if reply_end > cip_data.len() || reply_start >= reply_end {
                results.push(Err(BatchError::Other(
                    "Invalid reply boundaries".to_string(),
                )));
                continue;
            }

            let reply_data = &cip_data[reply_start..reply_end];

            tracing::trace!(
                "Reply {} at offset {}: start={}, end={}, len={}",
                i,
                reply_offset,
                reply_start,
                reply_end,
                reply_data.len()
            );
            tracing::trace!("Reply {} data: {:02X?}", i, reply_data);

            let result = self.parse_individual_reply(reply_data, &operations[i]);
            results.push(result);
        }

        Ok(results)
    }

    /// Parses an individual service reply within a Multiple Service Packet response
    fn parse_individual_reply(
        &self,
        reply_data: &[u8],
        prepared: &PreparedBatchOperation,
    ) -> std::result::Result<Option<PlcValue>, BatchError> {
        if reply_data.len() < 4 {
            return Err(BatchError::SerializationError(
                "Reply too short".to_string(),
            ));
        }

        tracing::trace!(
            "Parsing individual reply ({} bytes): {:02X?}",
            reply_data.len(),
            reply_data
        );

        // Each individual reply in Multiple Service Response has the same format as standalone CIP response:
        // [0] = Service Code (0xCC for read response, 0xCD for write response)
        // [1] = Reserved (0x00)
        // [2] = General Status (0x00 for success)
        // [3] = Additional Status Size (0x00)
        // [4..] = Response data (for reads) or empty (for writes)

        let service_code = reply_data[0];
        let general_status = reply_data[2];

        tracing::trace!(
            "Service code: 0x{:02X}, Status: 0x{:02X}",
            service_code,
            general_status
        );

        if general_status != 0x00 {
            let error_msg = self.get_cip_error_message(general_status);
            return Err(BatchError::CipError {
                status: general_status,
                message: error_msg,
            });
        }

        match &prepared.operation {
            BatchOperation::Write { .. } => {
                // Write operations return no data on success
                Ok(None)
            }
            BatchOperation::Read { .. } => {
                // Read operations return data starting at offset 4
                if reply_data.len() < 6 {
                    return Err(BatchError::SerializationError(
                        "Read reply too short for data".to_string(),
                    ));
                }

                // Parse the data directly (skip the 4-byte header)
                // Data format: [type_low, type_high, value_bytes...]
                let data = &reply_data[4..];
                tracing::trace!("Parsing data ({} bytes): {:02X?}", data.len(), data);

                if data.len() < 2 {
                    return Err(BatchError::SerializationError(
                        "Data too short for type".to_string(),
                    ));
                }

                let data_type = u16::from_le_bytes([data[0], data[1]]);
                let value_data = &data[2..];

                if let Some(classification) = &prepared.array_classification {
                    let returned_is_packed_bool = data_type == values::BOOL_ARRAY_DWORD;
                    if classification.generation != self.schema_generation()
                        || returned_is_packed_bool != classification.is_packed_bool
                    {
                        return Err(BatchError::DataTypeMismatch {
                            expected: if classification.is_packed_bool {
                                "packed BOOL array DWORD".to_string()
                            } else {
                                "ordinary array element".to_string()
                            },
                            actual: format!("CIP type 0x{data_type:04X}"),
                        });
                    }
                }

                tracing::trace!(
                    "Data type: 0x{:04X}, Value data ({} bytes): {:02X?}",
                    data_type,
                    value_data.len(),
                    value_data
                );

                if data_type == values::BOOL_ARRAY_DWORD {
                    if value_data.len() < 4 {
                        return Err(BatchError::SerializationError(
                            "Missing packed BOOL array DWORD value".to_string(),
                        ));
                    }

                    let packed_value = u32::from_le_bytes([
                        value_data[0],
                        value_data[1],
                        value_data[2],
                        value_data[3],
                    ]);

                    if let BatchOperation::Read { tag_name } = &prepared.operation
                        && let Some((_base_name, index)) = self.parse_array_element_access(tag_name)
                    {
                        let bit_index = index % 32;
                        let value = (packed_value >> bit_index) & 1 != 0;
                        tracing::trace!(
                            "Parsed packed BOOL array element '{}' from DWORD 0x{:08X} using bit {} -> {}",
                            tag_name,
                            packed_value,
                            bit_index,
                            value
                        );
                        return Ok(Some(PlcValue::Bool(value)));
                    }
                }

                match self.value_codec {
                    Some(codec) => codec.decode(data_type, value_data),
                    None => values::decode_payload(data_type, value_data),
                }
                .map(Some)
                .map_err(|e| BatchError::SerializationError(e.to_string()))
            }
        }
    }

    fn prepared_read_needs_schema_recovery(
        &self,
        prepared: &PreparedBatchOperation,
        result: &std::result::Result<Option<PlcValue>, BatchError>,
    ) -> bool {
        if !matches!(prepared.operation, BatchOperation::Read { .. }) {
            return false;
        }
        let Some(classification) = &prepared.array_classification else {
            return false;
        };
        if classification.generation != self.schema_generation() {
            return true;
        }
        match result {
            Err(BatchError::DataTypeMismatch { .. }) => true,
            Err(BatchError::CipError { status, .. }) => {
                matches!(*status, 0x04 | 0x05 | 0x16 | 0xFF)
            }
            _ => false,
        }
    }
}

impl ReadTarget<'_> {
    /// Complete type-prefixed maximum for the original accepted storage set.
    /// Variable structures/text retain their independent configured aggregate cap.
    pub fn receiving_bytes(kinds: &[u16], variable_limit: usize) -> crate::error::Result<usize> {
        if kinds.is_empty() || kinds.len() > 16 || variable_limit == 0 {
            return Err(crate::error::EtherNetIpError::Protocol(
                "Invalid native receiving contract".into(),
            ));
        }
        let mut maximum = 0usize;
        for kind in kinds {
            let bytes = match kind {
                0xC1 | 0xC2 | 0xC6 => 3,
                0xC3 | 0xC7 => 4,
                0xC4 | 0xC8 | 0xCA | 0xD3 => 6,
                0xC5 | 0xC9 | 0xCB => 10,
                0xD0 | 0xDA | 0xCE | 0xA0 | 0x02A0 => variable_limit,
                _ => {
                    return Err(crate::error::EtherNetIpError::Protocol(
                        "Unsupported native receiving kind".into(),
                    ));
                }
            };
            maximum = maximum.max(bytes);
        }
        Ok(maximum.min(variable_limit))
    }

    /// Physical payload bounds include type/descriptor octets. Fixed kinds retain
    /// their true width even when a separate local value cap refuses that leaf.
    fn reply_payload_bounds(&self) -> crate::error::Result<RangeInclusive<usize>> {
        let mut minimum = usize::MAX;
        let mut maximum = 0usize;
        for kind in self.accepted_types {
            let variable_minimum = match kind {
                0xD0 => Some(4),
                0xDA => Some(3),
                0xCE => Some(6),
                0xA0 => Some(2),
                0x02A0 => Some(4),
                _ => None,
            };
            let (low, high) = if let Some(low) = variable_minimum {
                (low, self.value_bytes.max(low))
            } else {
                let width = Self::receiving_bytes(std::slice::from_ref(kind), usize::MAX)?;
                (width, width)
            };
            minimum = minimum.min(low);
            maximum = maximum.max(high);
        }
        if maximum == 0 {
            return Err(crate::error::EtherNetIpError::Protocol(
                "Empty native reply storage set".into(),
            ));
        }
        Ok(minimum..=maximum)
    }

    /// Maximal ordered prefix fitting request and complete CPF/CIP reply bounds.
    /// Each item is an encoded request and its type-prefixed reply payload bounds.
    /// A single bare read admits the minimum valid reply; larger values may be
    /// fragmented or locally refused under the original aggregate value cap.
    pub fn packet_prefix(
        lengths: impl IntoIterator<Item = crate::error::Result<(usize, RangeInclusive<usize>)>>,
        max_operations: usize,
        packet_bytes: usize,
        response_bytes: usize,
        response_envelope_bytes: usize,
    ) -> crate::error::Result<usize> {
        let invalid = || {
            crate::error::EtherNetIpError::Protocol(
                "Invalid or overflowing typed packet capacity".into(),
            )
        };
        if max_operations == 0 || packet_bytes == 0 || response_bytes == 0 {
            return Err(invalid());
        }
        let mut count = 0usize;
        let mut request_payload = 0usize;
        let mut reply_payload = 0usize;
        for item in lengths
            .into_iter()
            .take(max_operations.min(usize::from(u16::MAX)))
        {
            let (length, bounds) = item?;
            if length == 0 || bounds.is_empty() || *bounds.start() == 0 {
                return Err(invalid());
            }
            let next_request = request_payload.checked_add(length).ok_or_else(invalid)?;
            let next_reply = reply_payload
                .checked_add(*bounds.end())
                .ok_or_else(invalid)?;
            let next_count = count + 1;
            let request = if next_count == 1 {
                next_request
            } else {
                next_request
                    .checked_add(8 + next_count * 2)
                    .ok_or_else(invalid)?
            };
            let reply = if next_count == 1 {
                response_envelope_bytes
                    .checked_add(4)
                    .and_then(|bytes| bytes.checked_add(*bounds.start()))
            } else {
                response_envelope_bytes
                    .checked_add(6)
                    .and_then(|bytes| bytes.checked_add(next_count * 6))
                    .and_then(|bytes| bytes.checked_add(next_reply))
            }
            .ok_or_else(invalid)?;
            if request > packet_bytes || reply > response_bytes {
                if count == 0 {
                    let (resource, limit) = if request > packet_bytes {
                        ("one typed request", packet_bytes)
                    } else {
                        ("one typed reply", response_bytes)
                    };
                    return Err(crate::error::EtherNetIpError::MetadataCapacity {
                        resource,
                        limit,
                    });
                }
                break;
            }
            request_payload = next_request;
            reply_payload = next_reply;
            count = next_count;
        }
        if count == 0 {
            return Err(invalid());
        }
        Ok(count)
    }
}

#[cfg(test)]
mod tests {
    use super::{EipClient, PreparedArrayClassification, PreparedBatchOperation, ReadTarget};
    use crate::batch::{BatchConfig, BatchError, BatchOperation};
    use crate::types::PlcValue;

    #[test]
    fn original_response_boundaries_keep_cpf_offsets_padding_and_bare_fallback()
    -> crate::error::Result<()> {
        let prefix = |count, value, response, envelope| {
            ReadTarget::packet_prefix(
                std::iter::repeat_n((8, value), count).map(Ok),
                16,
                504,
                response,
                envelope,
            )
        };
        assert_eq!(prefix(3, 6..=6, 58, 16)?, 3);
        assert_eq!(prefix(3, 6..=6, 57, 16)?, 2);
        assert_eq!(prefix(1, 6..=6, 26, 16)?, 1);
        assert!(matches!(
            prefix(1, 6..=6, 25, 16),
            Err(crate::error::EtherNetIpError::MetadataCapacity {
                resource: "one typed reply",
                limit: 25
            })
        ));
        assert!(matches!(
            ReadTarget::packet_prefix([Ok((505, 6..=6))], 16, 504, 26, 16),
            Err(crate::error::EtherNetIpError::MetadataCapacity {
                resource: "one typed request",
                limit: 504
            })
        ));
        assert_eq!(prefix(1, 4..=65535, 65535, 16)?, 1);
        assert_eq!(prefix(1, 3..=10, 23, 16)?, 1);
        assert_eq!(
            ReadTarget::packet_prefix([Ok((504, 6..=6))], 16, 504, 34, 16)?,
            1
        );
        for (envelope, expected) in [(16, vec![5, 5, 5, 1]), (20, vec![4, 4, 4, 4])] {
            let mut remaining = 16;
            let mut groups = Vec::new();
            while remaining > 0 {
                let count = prefix(remaining, 92..=92, 512, envelope)?;
                groups.push(count);
                remaining -= count;
            }
            assert_eq!(groups, expected);
        }
        Ok(())
    }

    #[test]
    fn typed_packet_prefix_preserves_bare_and_maximal_msp_byte_count_boundaries()
    -> crate::error::Result<()> {
        assert_eq!(
            ReadTarget::packet_prefix([Ok((494, 6..=6)), Ok((1, 6..=6))], 16, 494, 65535, 16)?,
            1
        );
        assert_eq!(
            ReadTarget::packet_prefix(
                std::iter::repeat_n((100, 6..=6), 5).map(Ok),
                16,
                420,
                65535,
                16
            )?,
            4
        );
        assert_eq!(
            ReadTarget::packet_prefix(
                std::iter::repeat_n((100, 6..=6), 4).map(Ok),
                3,
                420,
                65535,
                16
            )?,
            3
        );
        assert!(ReadTarget::packet_prefix([Ok((495, 6..=6))], 16, 494, 65535, 16).is_err());
        assert!(ReadTarget::packet_prefix([], 16, 494, 65535, 16).is_err());
        assert!(ReadTarget::packet_prefix([Ok((1, 6..=6))], 0, 494, 65535, 16).is_err());
        assert!(
            ReadTarget::packet_prefix(
                [Ok((usize::MAX, 6..=6)), Ok((1, 6..=6))],
                16,
                usize::MAX,
                65535,
                16
            )
            .is_err()
        );
        Ok(())
    }

    fn prepared_read(name: &str, service_len: usize) -> PreparedBatchOperation {
        PreparedBatchOperation {
            operation: BatchOperation::Read {
                tag_name: name.to_string(),
            },
            service_request: vec![0x4C; service_len],
            array_classification: None,
        }
    }

    fn classified_read(
        client: &EipClient,
        tag_name: &str,
        is_packed_bool: bool,
    ) -> PreparedBatchOperation {
        let array_path = client
            .parse_array_element_access(tag_name)
            .expect("test tag should be an array element")
            .0;
        PreparedBatchOperation {
            operation: BatchOperation::Read {
                tag_name: tag_name.to_string(),
            },
            service_request: Vec::new(),
            array_classification: Some(PreparedArrayClassification {
                array_path,
                is_packed_bool,
                generation: client.schema_generation(),
            }),
        }
    }

    #[test]
    fn batch_packing_respects_packet_size_and_operation_count() {
        let mut client = EipClient::new_unconnected_for_testing();
        client.configure_batch_operations(BatchConfig {
            max_operations_per_packet: 4,
            max_packet_size: 80,
            ..BatchConfig::default()
        });

        let operations: Vec<_> = (0..10)
            .map(|index| prepared_read(&format!("Tag{index}"), 20))
            .collect();
        let groups = client.pack_prepared_operations(operations);

        assert!(
            groups.len() > 1,
            "expected packet-size budget to split the batch"
        );
        for group in &groups {
            assert!(
                group.len() <= 4,
                "group exceeds max_operations_per_packet: {}",
                group.len()
            );
            assert!(
                client.group_wire_len(group) <= 80,
                "group exceeds max_packet_size: {}",
                client.group_wire_len(group)
            );
        }
    }

    #[test]
    fn batch_packing_keeps_single_oversized_operation() {
        let mut client = EipClient::new_unconnected_for_testing();
        client.configure_batch_operations(BatchConfig {
            max_operations_per_packet: 20,
            max_packet_size: 32,
            ..BatchConfig::default()
        });

        let groups = client.pack_prepared_operations(vec![
            prepared_read("TooLarge", 64),
            prepared_read("Small1", 4),
            prepared_read("Small2", 4),
        ]);

        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0].len(), 1);
        assert!(
            client.group_wire_len(&groups[0]) > 32,
            "single oversized operation should be sent alone, not dropped"
        );
        assert!(
            client.group_wire_len(&groups[1]) <= 32,
            "small trailing operations should share a packet"
        );
    }

    #[test]
    fn batch_reply_detects_both_packed_bool_transition_directions() {
        let client = EipClient::new_unconnected_for_testing();
        let ordinary = classified_read(&client, "ControllerArray[40]", false);
        let packed = classified_read(&client, "Program:Main.BoolArray[63]", true);

        let packed_reply = [0xCC, 0, 0, 0, 0xD3, 0, 0, 0, 0, 0];
        let ordinary_reply = [0xCC, 0, 0, 0, 0xC4, 0, 42, 0, 0, 0];

        assert!(matches!(
            client.parse_individual_reply(&packed_reply, &ordinary),
            Err(BatchError::DataTypeMismatch { .. })
        ));
        assert!(matches!(
            client.parse_individual_reply(&ordinary_reply, &packed),
            Err(BatchError::DataTypeMismatch { .. })
        ));
    }

    #[test]
    fn ordinary_array_type_change_dint_to_real_stays_addressing_compatible() {
        let client = EipClient::new_unconnected_for_testing();
        let ordinary = classified_read(&client, "Program:Main.Values[5]", false);
        let real_reply = [0xCC, 0, 0, 0, 0xCA, 0, 0, 0, 0x80, 0x3F];

        assert!(matches!(
            client.parse_individual_reply(&real_reply, &ordinary),
            Ok(Some(PlcValue::Real(value))) if value == 1.0
        ));
    }

    #[tokio::test]
    async fn generation_change_and_symbol_errors_are_recoverable_for_reads_only() {
        let client = EipClient::new_unconnected_for_testing();
        let read = classified_read(&client, "ControllerArray[33]", true);
        let write = PreparedBatchOperation {
            operation: BatchOperation::Write {
                tag_name: "ControllerArray[33]".to_string(),
                value: PlcValue::Bool(true),
            },
            service_request: Vec::new(),
            array_classification: read.array_classification.clone(),
        };

        client.refresh_schema().await;

        assert!(client.prepared_read_needs_schema_recovery(&read, &Ok(None)));
        assert!(client.prepared_read_needs_schema_recovery(
            &read,
            &Err(BatchError::CipError {
                status: 0x05,
                message: "Path destination unknown".to_string(),
            })
        ));
        assert!(!client.prepared_read_needs_schema_recovery(
            &write,
            &Err(BatchError::CipError {
                status: 0x05,
                message: "Path destination unknown".to_string(),
            })
        ));
    }
}
