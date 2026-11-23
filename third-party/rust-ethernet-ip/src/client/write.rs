//! Immutable native control preparation; no logical write is replayed.
use super::{
    EipClient,
    controller::{Revision, SymbolicModel},
    operation::Operation,
    qualified::{RawTemplate, TemplateMember},
    selection::TagSelection,
};
use crate::{
    PlcValue,
    error::{EtherNetIpError, Result},
    protocol::{
        Decode,
        cip::{CipResponse, symbol::SymbolPage},
    },
};
use std::{error::Error, fmt};

/// Exact owned failure evidence from preparation or once-only physical dispatch.
pub struct WriteFailure {
    /// Original native error, never reconstructed by parsing diagnostic strings.
    pub error: EtherNetIpError,
    /// Whether any control packet reached its actual native write poll.
    pub writer_entered: bool,
    /// Complete remote preparation/service failure, when observed.
    pub native_status: Option<CipResponse>,
    /// Complete matching control reply observed before a later guard failed.
    pub observed_write_reply: Option<CipResponse>,
    /// Sole native owner returned only when no control writer was entered and stream is quiescent.
    pub client: Option<EipClient>,
}
impl fmt::Debug for WriteFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WriteFailure")
            .field("error", &self.error)
            .field("writer_entered", &self.writer_entered)
            .field("quiescent", &self.client.is_some())
            .finish()
    }
}
impl fmt::Display for WriteFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.error.fmt(f)
    }
}
impl Error for WriteFailure {}
/// A validated native reply and its sole quiescent connection owner.
pub struct WriteCompletion {
    /// Same original native connection, never silently reconnected.
    pub client: EipClient,
    /// Full service/general/additional status; acceptance does not prove field actuation.
    pub status: CipResponse,
}
/// Original aggregate type-prefixed value and immutable command-work capacities.
#[derive(Debug, Clone, Copy)]
pub struct WriteLimits {
    /// Complete native type/descriptor plus value bytes across fragments.
    pub value_bytes: usize,
    /// Native preparation/encoded/packet working data admitted before ownership growth.
    pub working_bytes: usize,
}
impl WriteLimits {
    fn validate(self) -> Result<()> {
        if self.value_bytes < 3 || self.working_bytes == 0 {
            return Err(EtherNetIpError::Protocol(
                "Invalid native write capacities".into(),
            ));
        }
        Ok(())
    }
    /// Conservative owned encoded/payload/packet work for one original native control.
    pub fn required_working_bytes(value_bytes: usize, response_bytes: usize) -> Result<usize> {
        value_bytes
            .checked_mul(8)
            .and_then(|bytes| bytes.checked_add(response_bytes.checked_mul(4)?))
            .and_then(|bytes| {
                bytes.checked_add(
                    8192 + std::mem::size_of::<WritePlan>() + std::mem::size_of::<WriteFailure>(),
                )
            })
            .ok_or_else(|| {
                EtherNetIpError::Protocol("Native control working layout overflow".into())
            })
    }
    fn value(self, bytes: usize) -> Result<()> {
        if bytes > self.value_bytes {
            return Err(EtherNetIpError::MetadataCapacity {
                resource: "control value bytes",
                limit: self.value_bytes,
            });
        }
        Ok(())
    }
}

/// One immutable native command prepared without entering a control writer.
pub struct WritePlan {
    client: EipClient,
    packets: Vec<Vec<u8>>,
    revision: Option<Revision>,
    generation: u64,
}
impl WritePlan {
    /// Fixed owned error completion layout reserved by the host before native preparation.
    pub const fn failure_storage_bytes() -> usize {
        std::mem::size_of::<WriteFailure>()
    }
    /// Resolve native width and construct the immutable packet before the caller's dispatch grant.
    /// Reject shared transports before preparation performs any I/O.
    pub async fn prepare(
        mut client: EipClient,
        target: &TagSelection,
        value: PlcValue,
        operation: Operation,
        limits: WriteLimits,
    ) -> std::result::Result<Self, Box<WriteFailure>> {
        let sole_transport_owner = std::sync::Arc::get_mut(&mut client.stream).is_some();
        let mut native_status = None;
        let result = async {
            client.set_operation(operation)?;
            client
                .operation
                .as_mut()
                .ok_or_else(|| {
                    EtherNetIpError::Protocol("Missing native control operation".into())
                })?
                .begin_control();
            limits.validate()?;
            let response_bytes = client
                .operation
                .as_ref()
                .ok_or_else(|| {
                    EtherNetIpError::Protocol("Missing native control operation".into())
                })?
                .response_bytes();
            if WriteLimits::required_working_bytes(limits.value_bytes, response_bytes)?
                > limits.working_bytes
            {
                return Err(EtherNetIpError::MetadataCapacity {
                    resource: "control working bytes",
                    limit: limits.working_bytes,
                });
            }
            target.validate_read_capacity()?;
            target.validate_write(&value)?;
            let admission = client.controller.ok_or_else(|| {
                EtherNetIpError::Protocol(
                    "Write preparation requires original engineered controller admission".into(),
                )
            })?;
            if target.bit().is_some() && admission.policy.model != SymbolicModel::Logix {
                return Err(EtherNetIpError::Unsupported {
                    api: "prepared RMW",
                    reason: "Counted scalar model does not admit Logix RMW",
                });
            }
            if let PlcValue::String(text) = &value {
                client
                    .value_codec
                    .ok_or_else(|| {
                        EtherNetIpError::Protocol(
                            "Write preparation requires native value codec".into(),
                        )
                    })?
                    .encoded_len(text)?;
                let encoded = client
                    .value_codec
                    .ok_or_else(|| EtherNetIpError::Protocol("Missing native text codec".into()))?
                    .encoded_len(text)?;
                limits.value(encoded.checked_add(3).ok_or_else(|| {
                    EtherNetIpError::Protocol("STRING minimal value layout overflow".into())
                })?)?;
            }
            if !sole_transport_owner {
                return Err(EtherNetIpError::Protocol(
                    "Prepared native write requires sole transport ownership".into(),
                ));
            }
            let metadata_owner = std::sync::Arc::clone(&client.metadata_revision);
            let operation = client.operation.as_ref().ok_or_else(|| {
                EtherNetIpError::Protocol("Write preparation lost original operation".into())
            })?;
            let mut metadata_revision = operation
                .run(async { Ok(metadata_owner.lock().await) })
                .await?;
            let revision = client.controller_snapshot().await?;
            if *metadata_revision != revision {
                client.refresh_schema().await;
                *metadata_revision = revision;
            }
            let generation = client.schema_generation();
            let packets = if let Some(bit) = target.bit() {
                let request = client.build_read_request_with_count(target.name(), 1)?;
                let response = client.send_metadata_request(&request).await?;
                let data = client.extract_cip_from_response(&response, 0xCC)?;
                let reply = checked_reply(&data, 0xCC)?;
                if reply.status != 0 {
                    native_status = Some(reply);
                    return Err(EtherNetIpError::Protocol(
                        "Native bit-storage qualification rejected".into(),
                    ));
                }
                let type_bytes = reply
                    .data
                    .get(..2)
                    .ok_or_else(|| EtherNetIpError::Protocol("Missing bit-storage type".into()))?;
                let kind = u16::from_le_bytes([type_bytes[0], type_bytes[1]]);
                let width = match kind {
                    0xC2 | 0xC6 => 1,
                    0xC3 | 0xC7 => 2,
                    0xC4 | 0xC8 | 0xD3 => 4,
                    0xC5 | 0xC9 => 8,
                    _ => {
                        return Err(EtherNetIpError::Protocol(
                            "RMW requires exact native integer storage".into(),
                        ));
                    }
                };
                if (target.is_packed_boolean() && kind != 0xD3)
                    || usize::from(bit) >= width * 8
                    || reply.data.len() != width + 2
                {
                    return Err(EtherNetIpError::Protocol(
                        "RMW native storage width/type differs from original target".into(),
                    ));
                }
                let PlcValue::Bool(set) = value else {
                    return Err(EtherNetIpError::Protocol(
                        "RMW requires Boolean value".into(),
                    ));
                };
                let mut packet = vec![0x4E, (target.path().len() / 2) as u8];
                packet.extend_from_slice(target.path());
                packet.extend_from_slice(&(width as u16).to_le_bytes());
                let mask = 1u64 << bit;
                let or_mask = if set { mask } else { 0 };
                let and_mask = if set { u64::MAX } else { !mask };
                packet.extend_from_slice(&or_mask.to_le_bytes()[..width]);
                packet.extend_from_slice(&and_mask.to_le_bytes()[..width]);
                vec![packet]
            } else if let PlcValue::String(text) = &value {
                client
                    .prepare_text_packets(target, text, limits, &mut native_status, generation)
                    .await?
            } else {
                if matches!(value, PlcValue::Udt(_)) {
                    return Err(EtherNetIpError::Protocol(
                        "Container control is not a scalar service".into(),
                    ));
                }
                let bytes = match value {
                    PlcValue::Bool(_) | PlcValue::Sint(_) | PlcValue::Usint(_) => 3,
                    PlcValue::Int(_) | PlcValue::Uint(_) => 4,
                    PlcValue::Dint(_) | PlcValue::Udint(_) | PlcValue::Real(_) => 6,
                    _ => 10,
                };
                limits.value(bytes)?;
                vec![client.build_write_request(target.name(), &value)?]
            };
            let packet_bytes =
                packets
                    .iter()
                    .try_fold(std::mem::size_of::<Self>(), |total, packet| {
                        total
                            .checked_add(std::mem::size_of::<Vec<u8>>() + packet.capacity())
                            .ok_or_else(|| {
                                EtherNetIpError::Protocol(
                                    "Prepared control packet capacity overflow".into(),
                                )
                            })
                    })?;
            if packet_bytes > limits.working_bytes {
                return Err(EtherNetIpError::MetadataCapacity {
                    resource: "control working bytes",
                    limit: limits.working_bytes,
                });
            }
            if packets.iter().any(|packet| packet.len() > 494) {
                return Err(EtherNetIpError::Protocol(
                    "Prepared native command exceeds original single-packet service capacity"
                        .into(),
                ));
            }
            client.require_controller_snapshot(revision).await?;
            if client.schema_generation() != generation {
                return Err(EtherNetIpError::Protocol(
                    "Schema changed during native write preparation".into(),
                ));
            }
            let operation = client.operation.as_ref().ok_or_else(|| {
                EtherNetIpError::Protocol("Prepared write lost original operation".into())
            })?;
            if let Some(limits) = client.schema_limits {
                // The original two identity/revision guards after grant must fit before grant.
                // At most504 service bytes, CPF16 and configuredUCMM/route envelope per request.
                let route_bytes = client
                    .route_path_snapshot()
                    .map_or(0, |route| route.to_cip_bytes().len());
                let request_bytes = 504usize
                    .checked_add(16 + 14)
                    .and_then(|bytes| bytes.checked_add(route_bytes))
                    .ok_or_else(|| {
                        EtherNetIpError::Protocol("Native future guard layout overflow".into())
                    })?;
                let bytes = request_bytes
                    .checked_add(operation.response_bytes())
                    .and_then(|bytes| bytes.checked_mul(2))
                    .ok_or_else(|| {
                        EtherNetIpError::Protocol("Native future guard byte overflow".into())
                    })?;
                operation.preflight_metadata(limits, 2, bytes)?;
            }
            Ok((packets, revision, generation))
        }
        .await;
        match result {
            Ok((packets, revision, generation)) => Ok(Self {
                client,
                packets,
                revision,
                generation,
            }),
            Err(error) => {
                let reusable = sole_transport_owner && client.is_quiescent();
                Err(Box::new(WriteFailure {
                    error,
                    writer_entered: false,
                    native_status,
                    observed_write_reply: None,
                    client: reusable.then_some(client),
                }))
            }
        }
    }
    /// Recover the original quiescent owner after the host refuses its grant.
    pub fn into_client(self) -> EipClient {
        self.client
    }
    /// Consume the prepared command exactly once after the host's durable dispatch grant.
    pub async fn dispatch(mut self) -> std::result::Result<WriteCompletion, Box<WriteFailure>> {
        let mut observed_write_reply = None;
        let result = async {
            self.client
                .require_controller_snapshot(self.revision)
                .await?;
            if self.client.schema_generation() != self.generation {
                return Err(EtherNetIpError::Protocol(
                    "Prepared native command belongs to stale schema".into(),
                ));
            }
            let mut partial_rejection = false;
            for (accepted_fragments, packet) in self.packets.iter().enumerate() {
                let operation = self.client.operation.as_mut().ok_or_else(|| {
                    EtherNetIpError::Protocol("Prepared write lost original authority".into())
                })?;
                operation.check()?;
                operation.arm_control();
                let response = self.client.send_cip_request(packet).await;
                if let Some(operation) = self.client.operation.as_mut() {
                    operation.disarm_control();
                }
                let response = response?;
                let data = self.client.extract_cip_from_response(&response, packet[0] | 0x80)?;
                let reply = checked_reply(&data, packet[0] | 0x80)?;
                if !reply.data.is_empty() {
                    return Err(EtherNetIpError::Protocol(
                        "Unexpected prepared native write payload".into(),
                    ));
                }
                let rejected = reply.status != 0;
                observed_write_reply = Some(reply);
                if rejected {
                    partial_rejection = accepted_fragments > 0;
                    break;
                }
            }
            self.client
                .require_controller_snapshot(self.revision)
                .await?;
            self.client
                .operation
                .as_ref()
                .ok_or_else(|| {
                    EtherNetIpError::Protocol("Write completion lost original authority".into())
                })?
                .check()?;
            if partial_rejection { return Err(EtherNetIpError::Protocol("Native fragmented control rejected after an accepted prefix; effects are indeterminate".into())); }
            observed_write_reply.take().ok_or_else(|| {
                EtherNetIpError::Protocol("Native write status ownership missing".into())
            })
        }
        .await;
        match result {
            Ok(status) => Ok(WriteCompletion {
                client: self.client,
                status,
            }),
            Err(error) => {
                let started = self
                    .client
                    .operation
                    .as_ref()
                    .is_some_and(Operation::control_started);
                let quiescent = !started && self.client.is_quiescent();
                Err(Box::new(WriteFailure {
                    error,
                    writer_entered: started,
                    native_status: None,
                    observed_write_reply,
                    client: quiescent.then_some(self.client),
                }))
            }
        }
    }
}
impl EipClient {
    pub(super) async fn resolve_read_layout(
        &mut self,
        target: &TagSelection,
        generation: u64,
    ) -> Result<super::qualified::ReadLayout> {
        if self.schema_generation() != generation {
            return Err(layout_error("Stale original layout flight"));
        }
        let mut path = target.path();
        let first = PathSelector::read(&mut path)?;
        let (scope, root) = if first.name.starts_with(b"Program:") {
            if first.axes != 0 {
                return Err(layout_error("Indexed program scope"));
            }
            let used = target.path().len() - path.len();
            (&target.path()[..used], PathSelector::read(&mut path)?)
        } else {
            (&[][..], first)
        };
        let mut kind = self
            .resolve_symbol_kind(scope, root.name, generation)
            .await?;
        if self.schema_generation() != generation {
            return Err(layout_error("Schema changed during Symbol resolution"));
        }
        root.require_rank(kind)?;
        let mut visited = [0u16; 128];
        let mut depth = 0;
        let mut parent: Option<(usize, TemplateMember, Option<u32>)> = None;
        loop {
            if kind & 0x9000 == 0 && path.is_empty() {
                let native = kind & 0xFF;
                super::ReadTarget::receiving_bytes(std::slice::from_ref(&native), usize::MAX)?;
                if let Some((parent_bytes, member, index)) = parent {
                    let width = match native {
                        0xC1 | 0xC2 | 0xC6 => 1,
                        0xC3 | 0xC7 => 2,
                        0xC4 | 0xC8 | 0xCA | 0xD3 => 4,
                        0xC5 | 0xC9 | 0xCB => 8,
                        _ => {
                            return Err(layout_error(
                                "Variable atomic member has no fixed parent extent",
                            ));
                        }
                    };
                    if member.end_of_element(width, index)? > parent_bytes {
                        return Err(layout_error(
                            "Atomic member exceeds actual parent structure",
                        ));
                    }
                }
                return Ok(super::qualified::ReadLayout::Scalar(native));
            }
            if kind & 0x8000 == 0 || kind & 0x1000 != 0 {
                return Err(layout_error(
                    "Selected metadata is not an accessible structure",
                ));
            }
            let instance = kind & 0x0FFF;
            if instance == 0 || depth == visited.len() || visited[..depth].contains(&instance) {
                return Err(layout_error("Cyclic or excessively deep Template path"));
            }
            visited[depth] = instance;
            depth += 1;
            if self.schema_generation() != generation {
                return Err(layout_error("Schema changed before Template traversal"));
            }
            let selected = if path.is_empty() {
                None
            } else {
                Some(PathSelector::read(&mut path)?)
            };
            let project = |model: &RawTemplate| -> Result<TemplateStep> {
                let attributes = model.attributes;
                if let Some((parent_bytes, member, index)) = parent
                    && member.end_of_element(attributes.structure_size_bytes as usize, index)?
                        > parent_bytes
                {
                    return Err(layout_error(
                        "Selected member exceeds actual parent structure",
                    ));
                }
                if let Some(selected) = selected {
                    let member = model.member(selected.name)?;
                    selected.require_rank(member.kind)?;
                    if selected.axes > 1 {
                        return Err(layout_error(
                            "Template member has unsupported multidimensional scalar selection",
                        ));
                    }
                    if selected.axes == 1 && selected.indices[0] >= u32::from(member.info) {
                        return Err(layout_error(
                            "Template member index exceeds declared extent",
                        ));
                    }
                    Ok(TemplateStep::Member(
                        attributes,
                        member,
                        (selected.axes == 1).then_some(selected.indices[0]),
                    ))
                } else {
                    let capacity = model.text_capacity()?;
                    Ok(TemplateStep::Complete(attributes, capacity))
                }
            };
            let step = if let Some(step) =
                self.with_cached_template(u32::from(instance), project)?
            {
                step
            } else {
                let (attributes, definition) = self.read_udt_template(u32::from(instance)).await?;
                if self.schema_generation() != generation {
                    return Err(layout_error("Schema changed during Template traversal"));
                }
                let model = RawTemplate::new(self, attributes, definition, generation)?;
                let step = project(&model);
                self.retain_raw_template(u32::from(instance), model)?;
                step?
            };
            match step {
                TemplateStep::Complete(attributes, capacity) => {
                    return Ok(super::qualified::ReadLayout::Structured(
                        attributes, capacity,
                    ));
                }
                TemplateStep::Member(attributes, member, index) => {
                    parent = Some((attributes.structure_size_bytes as usize, member, index));
                    kind = member.kind;
                }
            }
        }
    }

    async fn resolve_symbol_kind(
        &self,
        scope: &[u8],
        wanted: &[u8],
        generation: u64,
    ) -> Result<u16> {
        if self.schema_generation() != generation {
            return Err(layout_error("Stale original Symbol flight"));
        }
        let scope_key = self.metadata_name_key(scope)?;
        let wanted_key = self.metadata_name_key(wanted)?;
        if let Some(found) = self.cached_symbol_kind(&scope_key, &wanted_key)? {
            return found.ok_or_else(|| layout_error("Requested root Symbol is absent"));
        }
        let mut model = self
            .schema_limits
            .map(|_| super::qualified::SymbolScope::new(generation));
        let mut start = 0u32;
        let mut found = None;
        loop {
            if self.schema_generation() != generation {
                return Err(layout_error("Schema changed before Symbol page"));
            }
            let mut request = vec![0x55, 0];
            request.extend_from_slice(scope);
            request.extend_from_slice(&[0x20, 0x6B]);
            if let Ok(short) = u16::try_from(start) {
                request.extend_from_slice(&[0x25, 0]);
                request.extend_from_slice(&short.to_le_bytes());
            } else {
                request.extend_from_slice(&[0x26, 0]);
                request.extend_from_slice(&start.to_le_bytes());
            }
            request[1] = u8::try_from((request.len() - 2) / 2)
                .map_err(|_| layout_error("Scoped Symbol path exceeds word capacity"))?;
            request.extend_from_slice(&[2, 0, 1, 0, 2, 0]);
            let response = self.send_metadata_request(&request).await?;
            if self.schema_generation() != generation {
                return Err(layout_error("Schema changed during Symbol page"));
            }
            let data = self.extract_cip_from_response(&response, 0xD5)?;
            let reply = checked_reply(&data, 0xD5)?;
            if !matches!(reply.status, 0 | 6) {
                return Err(EtherNetIpError::RemoteReply(reply));
            }
            let page = SymbolPage::new(&data)?;
            let last = page.last_instance();
            for record in page.records() {
                if record.instance_id < start {
                    return Err(layout_error("Symbol pagination did not advance"));
                }
                self.admit_metadata(0, 0, 1)?;
                let name = record.name;
                let kind = record.symbol_type;
                if let Some(model) = model.as_mut() {
                    self.admit_metadata_model(super::qualified::SymbolScope::record_bytes(name)?)?;
                    model.insert(name, kind)?;
                }
                if name.eq_ignore_ascii_case(wanted) {
                    found = Some(kind);
                }
            }
            if reply.status == 0 {
                if let Some(model) = model {
                    self.retain_symbol_scope(&scope_key, model)?;
                }
                return found.ok_or_else(|| layout_error("Requested root Symbol is absent"));
            }
            start = last
                .and_then(|instance| instance.checked_add(1))
                .ok_or_else(|| layout_error("Partial Symbol page cannot advance"))?;
        }
    }

    async fn qualify_text_value(
        &self,
        target: &TagSelection,
        limits: WriteLimits,
        status: &mut Option<CipResponse>,
        generation: u64,
    ) -> Result<CipResponse> {
        if self.schema_generation() != generation {
            return Err(layout_error("Stale original text qualification"));
        }
        let response = self
            .send_metadata_request(&self.build_read_request_with_count(target.name(), 1)?)
            .await?;
        let data = self.extract_cip_from_response(&response, 0xCC)?;
        let mut reply = checked_reply(&data, 0xCC)?;
        if !matches!(reply.status, 0 | 6) {
            *status = Some(reply);
            return Err(EtherNetIpError::Protocol(
                "STRING datatype qualification refused".into(),
            ));
        }
        limits.value(reply.data.len())?;
        if reply.status == 0 {
            return Ok(reply);
        }
        let prefix = if reply.data.starts_with(&[0xA0, 2]) {
            4
        } else {
            2
        };
        if reply.data.len() <= prefix {
            return Err(EtherNetIpError::Protocol(
                "Partial STRING read omitted value bytes".into(),
            ));
        }
        let descriptor = reply.data[..prefix].to_vec();
        self.admit_metadata_model(
            limits
                .value_bytes
                .checked_mul(3)
                .ok_or_else(|| EtherNetIpError::Protocol("STRING partial work overflow".into()))?,
        )?;
        loop {
            if self.schema_generation() != generation {
                return Err(EtherNetIpError::Protocol(
                    "Schema changed during STRING qualification".into(),
                ));
            }
            let offset = u32::try_from(reply.data.len() - prefix)
                .map_err(|_| EtherNetIpError::Protocol("STRING read offset overflow".into()))?;
            let request = self.build_read_fragmented_request(target.name(), 1, offset)?;
            let response = self.send_metadata_request(&request).await?;
            let data = self.extract_cip_from_response(&response, 0xD2)?;
            let part = checked_reply(&data, 0xD2)?;
            if !matches!(part.status, 0 | 6) {
                *status = Some(part);
                return Err(EtherNetIpError::Protocol(
                    "STRING fragmented qualification rejected".into(),
                ));
            }
            if part.data.get(..prefix) != Some(descriptor.as_slice()) || part.data.len() <= prefix {
                return Err(EtherNetIpError::Protocol(
                    "STRING fragmented qualification changed descriptor or made no progress".into(),
                ));
            }
            let chunk = &part.data[prefix..];
            let next = reply.data.len().checked_add(chunk.len()).ok_or_else(|| {
                EtherNetIpError::Protocol("STRING aggregate length overflow".into())
            })?;
            limits.value(next)?;
            reply.data.extend_from_slice(chunk);
            reply.status = part.status;
            if self.schema_generation() != generation {
                return Err(EtherNetIpError::Protocol(
                    "Schema changed during STRING qualification response".into(),
                ));
            }
            if reply.status == 0 {
                break;
            }
        }
        Ok(reply)
    }

    async fn prepare_text_packets(
        &mut self,
        target: &TagSelection,
        text: &str,
        limits: WriteLimits,
        status: &mut Option<CipResponse>,
        generation: u64,
    ) -> Result<Vec<Vec<u8>>> {
        let codec = self.value_codec.ok_or_else(|| {
            EtherNetIpError::Protocol("STRING control requires native codec".into())
        })?;
        let encoded_len = codec.encoded_len(text)?;
        let reply = self
            .qualify_text_value(target, limits, status, generation)
            .await?;
        let kind = reply
            .data
            .get(..2)
            .ok_or_else(|| EtherNetIpError::Protocol("STRING qualification omitted type".into()))?;
        let kind = u16::from_le_bytes([kind[0], kind[1]]);
        let (descriptor, prefix, capacity, fixed) = match kind {
            0xD0 => (2usize, 2usize, usize::from(u16::MAX), None),
            0xDA => (2, 1, usize::from(u8::MAX), None),
            0xCE => (2, 4, usize::from(u16::MAX), None),
            0x02A0 => {
                let admission = self.controller.ok_or_else(|| {
                    EtherNetIpError::Protocol("STRING structure lost controller admission".into())
                })?;
                if admission.policy.model != SymbolicModel::Logix {
                    return Err(EtherNetIpError::Unsupported {
                        api: "prepared structure write",
                        reason: "Counted symbolic model does not admit Logix structure writes",
                    });
                }
                let (attrs, capacity) = match self.resolve_read_layout(target, generation).await? {
                    super::qualified::ReadLayout::Structured(attrs, capacity) => (attrs, capacity),
                    super::qualified::ReadLayout::Scalar(_) => {
                        return Err(layout_error("Observed structure has atomic metadata"));
                    }
                };
                let expected_handle = reply.data.get(2..4).ok_or_else(|| {
                    EtherNetIpError::Protocol("STRING omitted structure handle".into())
                })?;
                if expected_handle != attrs.structure_handle.to_le_bytes() {
                    return Err(EtherNetIpError::Protocol(
                        "STRING observed handle differs from exact Template attribute".into(),
                    ));
                }
                (4, 4, capacity, Some(attrs.structure_size_bytes as usize))
            }
            _ => {
                return Err(EtherNetIpError::Protocol(
                    "Native observed type does not admit STRING control".into(),
                ));
            }
        };
        if encoded_len > capacity {
            return Err(EtherNetIpError::StringTooLong {
                max_length: capacity,
                actual_length: encoded_len,
            });
        }
        let old = reply
            .data
            .get(descriptor..)
            .ok_or_else(|| EtherNetIpError::Protocol("Truncated STRING descriptor".into()))?;
        let old_len = match prefix {
            1 => old.first().copied().map(usize::from),
            2 => old
                .get(..2)
                .map(|raw| usize::from(u16::from_le_bytes([raw[0], raw[1]]))),
            _ => old.get(..4).and_then(|raw| {
                usize::try_from(i32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]])).ok()
            }),
        }
        .filter(|length| *length <= capacity)
        .ok_or_else(|| EtherNetIpError::Protocol("Invalid observed STRING length".into()))?;
        if old.len() != fixed.unwrap_or(prefix + old_len) {
            return Err(EtherNetIpError::Protocol(
                "Observed STRING size differs from exact layout".into(),
            ));
        }
        let payload_len = fixed.unwrap_or(prefix + encoded_len);
        limits.value(
            payload_len
                .checked_add(descriptor)
                .ok_or_else(|| EtherNetIpError::Protocol("Control value length overflow".into()))?,
        )?;
        let working = payload_len
            .checked_mul(8)
            .and_then(|bytes| bytes.checked_add(4096))
            .ok_or_else(|| EtherNetIpError::Protocol("Control prepared layout overflow".into()))?;
        if working > limits.working_bytes {
            return Err(EtherNetIpError::MetadataCapacity {
                resource: "control working bytes",
                limit: limits.working_bytes,
            });
        }
        self.admit_metadata_model(payload_len.checked_mul(3).ok_or_else(|| {
            EtherNetIpError::Protocol("STRING prepared payload layout overflow".into())
        })?)?;
        let encoded = codec.encode_text(text)?;
        let mut payload = vec![0u8; payload_len];
        match prefix {
            1 => payload[0] = encoded_len as u8,
            2 => payload[..2].copy_from_slice(&(encoded_len as u16).to_le_bytes()),
            _ => payload[..4].copy_from_slice(&(encoded_len as u32).to_le_bytes()),
        }
        payload[prefix..prefix + encoded_len].copy_from_slice(&encoded);
        let mut packet = vec![0x4D, (target.path().len() / 2) as u8];
        packet.extend_from_slice(target.path());
        packet.extend_from_slice(&reply.data[..descriptor]);
        packet.extend_from_slice(&1u16.to_le_bytes());
        packet.extend_from_slice(&payload);
        if packet.len() <= 494 {
            return Ok(vec![packet]);
        }
        if kind != 0x02A0 {
            return Err(EtherNetIpError::Protocol(
                "Counted STRING exceeds original unfragmented service capacity".into(),
            ));
        }
        let handle = u16::from_le_bytes([reply.data[2], reply.data[3]]);
        let max = self.max_write_fragment_payload_len(target.name(), handle)?;
        let count = payload.len().div_ceil(max);
        let bytes = count
            .checked_mul(std::mem::size_of::<Vec<u8>>() + 494)
            .ok_or_else(|| {
                EtherNetIpError::Protocol("Immutable fragment model layout overflow".into())
            })?;
        self.admit_metadata_model(bytes)?;
        let mut packets = Vec::with_capacity(count);
        for (index, chunk) in payload.chunks(max).enumerate() {
            let offset = index
                .checked_mul(max)
                .and_then(|offset| u32::try_from(offset).ok())
                .ok_or_else(|| {
                    EtherNetIpError::Protocol("STRING fragment offset overflow".into())
                })?;
            packets.push(self.build_write_fragmented_request(
                target.name(),
                handle,
                offset,
                chunk,
            )?);
        }
        Ok(packets)
    }
}
fn layout_error(reason: &str) -> EtherNetIpError {
    EtherNetIpError::Protocol(format!("Native STRING metadata: {reason}"))
}
fn take_layout<'a>(bytes: &mut &'a [u8], length: usize) -> Result<&'a [u8]> {
    let value = bytes
        .get(..length)
        .ok_or_else(|| layout_error("Truncated metadata field"))?;
    *bytes = &bytes[length..];
    Ok(value)
}
#[derive(Clone, Copy)]
struct PathSelector<'a> {
    name: &'a [u8],
    indices: [u32; 3],
    axes: usize,
}
impl<'a> PathSelector<'a> {
    fn read(path: &mut &'a [u8]) -> Result<Self> {
        if take_layout(path, 1)? != [0x91] {
            return Err(layout_error("Expected symbolic EPATH segment"));
        }
        let length = usize::from(take_layout(path, 1)?[0]);
        let name = take_layout(path, length)?;
        if name.is_empty() {
            return Err(layout_error("Empty path symbol"));
        }
        if length % 2 != 0 && take_layout(path, 1)? != [0] {
            return Err(layout_error("Nonzero symbol alignment"));
        }
        let mut result = Self {
            name,
            indices: [0; 3],
            axes: 0,
        };
        while let Some(&segment @ (0x28..=0x2A)) = path.first() {
            if result.axes == 3 {
                return Err(layout_error("Too many array axes"));
            }
            take_layout(path, 1)?;
            let index = if segment == 0x28 {
                u32::from(take_layout(path, 1)?[0])
            } else {
                if take_layout(path, 1)? != [0] {
                    return Err(layout_error("Nonzero index alignment"));
                }
                if segment == 0x29 {
                    let raw = take_layout(path, 2)?;
                    u32::from(u16::from_le_bytes([raw[0], raw[1]]))
                } else {
                    let raw = take_layout(path, 4)?;
                    u32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]])
                }
            };
            result.indices[result.axes] = index;
            result.axes += 1;
        }
        Ok(result)
    }
    fn require_rank(self, kind: u16) -> Result<()> {
        if usize::from((kind >> 13) & 3) != self.axes {
            return Err(layout_error(
                "Array rank differs from explicit scalar selection",
            ));
        }
        Ok(())
    }
}
#[derive(Clone, Copy)]
enum TemplateStep {
    Complete(super::TemplateAttributes, usize),
    Member(super::TemplateAttributes, TemplateMember, Option<u32>),
}

fn checked_reply(data: &[u8], expected: u8) -> Result<CipResponse> {
    if data.len() < 4
        || data[0] != expected
        || data[1] != 0
        || data.len() < 4 + usize::from(data[3]) * 2
    {
        return Err(EtherNetIpError::Protocol(
            "Uncorrelated native prepared-write response".into(),
        ));
    }
    Ok(CipResponse::decode(&mut &*data)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn value_and_work_limits_refuse_exact_boundary_overflow() -> Result<()> {
        let limits = WriteLimits {
            value_bytes: 6,
            working_bytes: 8192,
        };
        limits.value(6)?;
        assert!(matches!(
            limits.value(7),
            Err(EtherNetIpError::MetadataCapacity {
                resource: "control value bytes",
                limit: 6
            })
        ));
        assert!(WriteLimits::required_working_bytes(usize::MAX, 1).is_err());
        assert!(WriteLimits::required_working_bytes(1, usize::MAX).is_err());
        assert!(WriteLimits::required_working_bytes(6, 64)? > 8192);
        Ok(())
    }

    #[test]
    fn string_shape_requires_original_types_offsets_count_and_real_capacity() -> Result<()> {
        let client = EipClient::new_unconnected_for_testing();
        let capacity = |members, size, raw: Vec<u8>| {
            RawTemplate::new(
                &client,
                super::super::TemplateAttributes {
                    structure_handle: 0x1234,
                    member_count: members,
                    definition_size_words: 15,
                    structure_size_bytes: size,
                },
                raw,
                client.schema_generation(),
            )
            .and_then(|model| model.text_capacity())
        };
        let mut definition = Vec::new();
        for (info, kind, offset) in [(0u16, 0xC4u16, 0u32), (82, 0x20C2, 4)] {
            definition.extend_from_slice(&info.to_le_bytes());
            definition.extend_from_slice(&kind.to_le_bytes());
            definition.extend_from_slice(&offset.to_le_bytes());
        }
        definition.extend_from_slice(b"STRING;ABCD\0LEN\0DATA\0");
        assert_eq!(capacity(2, 88, definition.clone())?, 82);
        for (index, byte) in [(2usize, 0xC3), (12, 5), (8, 0)] {
            let mut invalid = definition.clone();
            invalid[index] = byte;
            assert!(capacity(2, 88, invalid).is_err());
        }
        assert!(capacity(3, 88, definition.clone()).is_err());
        assert!(capacity(2, 87, definition).is_err());
        Ok(())
    }
    #[test]
    fn complete_write_status_preserves_all_255_additional_words() -> Result<()> {
        let mut data = vec![0xCD, 0, 0xFF, 255];
        for word in 0u16..255 {
            data.extend_from_slice(&word.to_le_bytes());
        }
        let reply = checked_reply(&data, 0xCD)?;
        assert_eq!(reply.status, 0xFF);
        assert_eq!(reply.additional_status.len(), 255);
        assert_eq!(reply.additional_status[254], 254);
        assert!(checked_reply(&data[..data.len() - 1], 0xCD).is_err());
        assert!(checked_reply(&data, 0xCE).is_err());
        Ok(())
    }

    #[tokio::test]
    async fn original_generation_cannot_rebase_before_layout_or_symbol_lookup() -> Result<()> {
        let mut client = EipClient::new_unconnected_for_testing();
        let original = client.schema_generation();
        let logical = crate::TagPath::parse("Outer.Nested[1]")?;
        let target =
            TagSelection::try_from((&logical, super::super::selection::AddressKind::Atomic))?;
        client.refresh_schema().await;
        assert!(
            matches!(client.resolve_read_layout(&target, original).await,
            Err(EtherNetIpError::Protocol(message)) if message.ends_with("Stale original layout flight"))
        );
        assert!(
            matches!(client.resolve_symbol_kind(&[], b"Outer", original).await,
            Err(EtherNetIpError::Protocol(message)) if message.ends_with("Stale original Symbol flight"))
        );
        assert!(client.is_quiescent());
        Ok(())
    }
}
