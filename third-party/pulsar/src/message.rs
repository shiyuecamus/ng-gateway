//! low level structures used to send and process raw messages
use std::convert::TryFrom;

use bytes::{Buf, BufMut, Bytes, BytesMut};
use nom::{
    bytes::streaming::take,
    combinator::{map_res, verify},
    number::streaming::{be_u16, be_u32},
    IResult,
};
use prost::{
    self,
    encoding::{decode_key, decode_varint, skip_field, DecodeContext, WireType},
    Message as ImplProtobuf,
};

use self::proto::*;
pub use self::proto::{BaseCommand, MessageMetadata as Metadata};
use crate::{connection::RequestKey, error::ConnectionError, executor::PayloadAdmission};

mod command_capacity;
mod metadata_backing;

pub(crate) use metadata_backing::{admit_metadata, BackingMeasure};

const CRC_CASTAGNOLI: crc::Crc<u32> = crc::Crc::<u32>::new(&crc::CRC_32_ISCSI);

/// Pulsar binary message
///
/// this structure holds any command sent to pulsar, like looking up a topic or
/// subscribing on a topic
#[derive(Debug, Clone)]
pub struct Message {
    /// Basic pulsar command, as defined in Pulsar's protobuf file
    pub command: BaseCommand,
    /// payload for topic messages
    pub payload: Option<Payload>,
}

/// Private transport envelope. The decoded message retires before its metadata credit.
pub(crate) struct InboundFrame {
    pub(crate) message: Message,
    pub(crate) metadata_owner: Option<Bytes>,
    pub(crate) command_owner: Option<Bytes>,
}

impl From<Message> for InboundFrame {
    fn from(message: Message) -> Self {
        Self {
            message,
            metadata_owner: None,
            command_owner: None,
        }
    }
}

impl InboundFrame {
    pub(crate) fn with_message<R>(
        mut self,
        extract: impl FnOnce(Message, &mut Option<Bytes>) -> R,
    ) -> R {
        if let Some(payload) = self.message.payload.as_mut() {
            payload.data_owner =
                combine_payload_owners(payload.data_owner.take(), self.metadata_owner.take());
        }
        let result = extract(self.message, &mut self.command_owner);
        drop(self.command_owner);
        result
    }
}

/// The consumer keeps metadata separate from the compressed or decoded body.
pub(crate) struct InboundPayload {
    pub(crate) payload: Payload,
    pub(crate) metadata_owner: Option<Bytes>,
}

impl From<Payload> for InboundPayload {
    fn from(payload: Payload) -> Self {
        Self {
            payload,
            metadata_owner: None,
        }
    }
}

struct PayloadOwners {
    data: Bytes,
    _metadata: Bytes,
}

impl AsRef<[u8]> for PayloadOwners {
    fn as_ref(&self) -> &[u8] {
        self.data.as_ref()
    }
}

pub(crate) fn combine_payload_owners(
    data: Option<Bytes>,
    metadata: Option<Bytes>,
) -> Option<Bytes> {
    match (data, metadata) {
        (Some(data), Some(metadata)) => Some(Bytes::from_owner(PayloadOwners {
            data,
            _metadata: metadata,
        })),
        (data, metadata) => data.or(metadata),
    }
}

impl Message {
    /// returns the message's RequestKey if present
    #[cfg_attr(feature = "telemetry", tracing::instrument(skip_all))]
    pub fn request_key(&self) -> Option<RequestKey> {
        match &self.command {
            BaseCommand {
                subscribe: Some(CommandSubscribe { request_id, .. }),
                ..
            }
            | BaseCommand {
                partition_metadata: Some(CommandPartitionedTopicMetadata { request_id, .. }),
                ..
            }
            | BaseCommand {
                partition_metadata_response:
                    Some(CommandPartitionedTopicMetadataResponse { request_id, .. }),
                ..
            }
            | BaseCommand {
                lookup_topic: Some(CommandLookupTopic { request_id, .. }),
                ..
            }
            | BaseCommand {
                lookup_topic_response: Some(CommandLookupTopicResponse { request_id, .. }),
                ..
            }
            | BaseCommand {
                producer: Some(CommandProducer { request_id, .. }),
                ..
            }
            | BaseCommand {
                producer_success: Some(CommandProducerSuccess { request_id, .. }),
                ..
            }
            | BaseCommand {
                unsubscribe: Some(CommandUnsubscribe { request_id, .. }),
                ..
            }
            | BaseCommand {
                seek: Some(CommandSeek { request_id, .. }),
                ..
            }
            | BaseCommand {
                ack_response:
                    Some(CommandAckResponse {
                        request_id: Some(request_id),
                        ..
                    }),
                ..
            }
            | BaseCommand {
                success: Some(CommandSuccess { request_id, .. }),
                ..
            }
            | BaseCommand {
                error: Some(CommandError { request_id, .. }),
                ..
            }
            | BaseCommand {
                consumer_stats: Some(CommandConsumerStats { request_id, .. }),
                ..
            }
            | BaseCommand {
                consumer_stats_response: Some(CommandConsumerStatsResponse { request_id, .. }),
                ..
            }
            | BaseCommand {
                get_last_message_id: Some(CommandGetLastMessageId { request_id, .. }),
                ..
            }
            | BaseCommand {
                get_last_message_id_response:
                    Some(CommandGetLastMessageIdResponse { request_id, .. }),
                ..
            }
            | BaseCommand {
                get_topics_of_namespace: Some(CommandGetTopicsOfNamespace { request_id, .. }),
                ..
            }
            | BaseCommand {
                get_topics_of_namespace_response:
                    Some(CommandGetTopicsOfNamespaceResponse { request_id, .. }),
                ..
            }
            | BaseCommand {
                get_schema: Some(CommandGetSchema { request_id, .. }),
                ..
            }
            | BaseCommand {
                get_schema_response: Some(CommandGetSchemaResponse { request_id, .. }),
                ..
            } => Some(RequestKey::RequestId(*request_id)),
            // the broker fails the sends it gets after fencing the topic (e.g. to unload it),
            // right before closing the producer: handle both alike
            BaseCommand {
                send_error:
                    Some(CommandSendError {
                        producer_id, error, ..
                    }),
                ..
            } if *error == ServerError::PersistenceError as i32 => {
                Some(RequestKey::CloseProducer {
                    producer_id: *producer_id,
                })
            }
            BaseCommand {
                send:
                    Some(CommandSend {
                        producer_id,
                        sequence_id,
                        ..
                    }),
                ..
            }
            | BaseCommand {
                send_error:
                    Some(CommandSendError {
                        producer_id,
                        sequence_id,
                        ..
                    }),
                ..
            }
            | BaseCommand {
                send_receipt:
                    Some(CommandSendReceipt {
                        producer_id,
                        sequence_id,
                        ..
                    }),
                ..
            } => Some(RequestKey::ProducerSend {
                producer_id: *producer_id,
                sequence_id: *sequence_id,
            }),
            BaseCommand {
                active_consumer_change: Some(CommandActiveConsumerChange { consumer_id, .. }),
                ..
            }
            | BaseCommand {
                message: Some(CommandMessage { consumer_id, .. }),
                ..
            }
            | BaseCommand {
                flow: Some(CommandFlow { consumer_id, .. }),
                ..
            }
            | BaseCommand {
                redeliver_unacknowledged_messages:
                    Some(CommandRedeliverUnacknowledgedMessages { consumer_id, .. }),
                ..
            }
            | BaseCommand {
                reached_end_of_topic: Some(CommandReachedEndOfTopic { consumer_id }),
                ..
            }
            | BaseCommand {
                ack: Some(CommandAck { consumer_id, .. }),
                ..
            } => Some(RequestKey::Consumer {
                consumer_id: *consumer_id,
            }),
            BaseCommand {
                close_consumer:
                    Some(CommandCloseConsumer {
                        consumer_id,
                        request_id,
                    }),
                ..
            } => Some(RequestKey::CloseConsumer {
                consumer_id: *consumer_id,
                request_id: *request_id,
            }),
            BaseCommand {
                close_producer: Some(CommandCloseProducer { producer_id, .. }),
                ..
            } => Some(RequestKey::CloseProducer {
                producer_id: *producer_id,
            }),
            BaseCommand {
                auth_challenge: Some(CommandAuthChallenge { .. }),
                ..
            } => Some(RequestKey::AuthChallenge),
            BaseCommand {
                connect: Some(_), ..
            }
            | BaseCommand {
                connected: Some(_), ..
            }
            | BaseCommand { ping: Some(_), .. }
            | BaseCommand { pong: Some(_), .. } => None,
            _ => {
                match base_command::Type::try_from(self.command.r#type) {
                    Ok(type_) => {
                        warn!(
                            "Unexpected payload for command of type {:?}. This is likely a bug!",
                            type_
                        );
                    }
                    Err(unknown_enum) => {
                        warn!(
                            "Received BaseCommand of unexpected type {}: {}",
                            self.command.r#type, unknown_enum
                        );
                    }
                }
                None
            }
        }
    }
}

/// A connection-owned send frame shares the producer's existing data allocation.
#[derive(Debug)]
pub(crate) struct OutboundFrame {
    pub(crate) command: BaseCommand,
    pub(crate) payload: Option<OutboundPayload>,
}

impl OutboundFrame {
    pub(crate) fn frame(&self) -> Frame<'_> {
        Frame {
            command: &self.command,
            payload: self
                .payload
                .as_ref()
                .map(|payload| (&payload.metadata, payload.data.as_ref())),
        }
    }
}

impl From<Message> for OutboundFrame {
    fn from(message: Message) -> Self {
        Self {
            command: message.command,
            payload: message.payload.map(|payload| {
                OutboundPayload::new(payload.metadata, payload.data, payload.data_owner)
            }),
        }
    }
}

#[derive(Debug)]
pub(crate) struct OutboundPayload {
    pub(crate) metadata: Metadata,
    pub(crate) data: Bytes,
    // Release credit after dropping the backing it admits.
    metadata_owner: Option<Bytes>,
}

impl OutboundPayload {
    pub(crate) fn new(metadata: Metadata, data: Vec<u8>, capacity: Option<Bytes>) -> Self {
        let data = match capacity {
            Some(capacity) => Bytes::from_owner(RetainedOutboundData {
                data,
                _capacity: capacity,
            }),
            None => Bytes::from(data),
        };
        Self {
            metadata,
            data,
            metadata_owner: None,
        }
    }

    pub(crate) fn with_metadata_owner(mut self, owner: Option<Bytes>) -> Self {
        self.metadata_owner = owner;
        self
    }

    pub(crate) fn apply_schema(
        &mut self,
        fallback: Option<&[u8]>,
        admission: Option<&PayloadAdmission>,
    ) -> Result<(), ConnectionError> {
        if let (None, Some(schema)) = (&self.metadata.schema_version, fallback) {
            let owner = admit_metadata(admission, || Some(schema.len()))?;
            self.metadata.schema_version = Some(schema.to_vec());
            self.metadata_owner = combine_payload_owners(self.metadata_owner.take(), owner);
        }
        Ok(())
    }

    pub(crate) fn try_for_send(
        &self,
        producer_name: &str,
        admission: Option<&PayloadAdmission>,
    ) -> Result<Self, ConnectionError> {
        let metadata_owner = admit_metadata(admission, || {
            self.metadata
                .heap_bytes(BackingMeasure::Cloned)?
                .checked_add(producer_name.len())
        })?;
        let mut metadata = self.metadata.clone();
        metadata.producer_name = producer_name.to_owned();
        Ok(Self {
            metadata,
            data: self.data.clone(),
            metadata_owner,
        })
    }
}

struct RetainedOutboundData {
    data: Vec<u8>,
    // Drop the payload allocation before releasing its original credit.
    _capacity: Bytes,
}

impl AsRef<[u8]> for RetainedOutboundData {
    fn as_ref(&self) -> &[u8] {
        &self.data
    }
}

#[derive(Clone, Copy)]
pub(crate) struct Frame<'a> {
    command: &'a BaseCommand,
    payload: Option<(&'a Metadata, &'a [u8])>,
}

impl Message {
    fn frame(&self) -> Frame<'_> {
        Frame {
            command: &self.command,
            payload: self
                .payload
                .as_ref()
                .map(|payload| (&payload.metadata, payload.data.as_slice())),
        }
    }
}

/// tokio and async-std codec for Pulsar messages
pub struct Codec;

pub(crate) struct FrameLayout {
    pub(crate) len: usize,
    command_len: u32,
    metadata_len: u32,
}

impl FrameLayout {
    pub(crate) fn new(frame: Frame<'_>) -> Result<Self, ConnectionError> {
        let command = frame.command.encoded_len();
        let (metadata, payload, header) = frame
            .payload
            .map(|(metadata, data)| (metadata.encoded_len(), data.len(), 18))
            .unwrap_or((0, 0, 8));
        let len = command
            .checked_add(metadata)
            .and_then(|len| len.checked_add(payload))
            .and_then(|len| len.checked_add(header))
            .ok_or_else(|| ConnectionError::Encoding("Pulsar frame length overflow".into()))?;
        if len - 4 > u32::MAX as usize {
            return Err(ConnectionError::Encoding(
                "Pulsar frame exceeds its protocol length field".into(),
            ));
        }
        Ok(Self {
            len,
            command_len: command as u32,
            metadata_len: metadata as u32,
        })
    }
}

impl Codec {
    pub(crate) fn encode_frame(
        frame: Frame<'_>,
        layout: FrameLayout,
        dst: &mut BytesMut,
    ) -> Result<(), ConnectionError> {
        let start = dst.len();
        if dst.capacity() - start < layout.len {
            return Err(ConnectionError::Encoding(
                "insufficient Pulsar wire buffer capacity".into(),
            ));
        }
        let result = (|| {
            // totalSize excludes its own four-byte field.
            dst.put_u32((layout.len - 4) as u32);
            dst.put_u32(layout.command_len);
            frame.command.encode(&mut *dst)?;
            if let Some((metadata, data)) = frame.payload {
                dst.put_u16(0x0e01);
                let crc_offset = dst.len();
                dst.put_u32(0);
                let metadata_offset = dst.len();
                dst.put_u32(layout.metadata_len);
                metadata.encode(&mut *dst)?;
                dst.put_slice(data);
                let crc = CRC_CASTAGNOLI.checksum(&dst[metadata_offset..]);
                dst[crc_offset..metadata_offset].copy_from_slice(&crc.to_be_bytes());
            }
            Ok(())
        })();
        if result.is_err() {
            dst.truncate(start);
        }
        trace!("Encoder writing {} bytes", dst.len() - start);
        result
    }

    pub(crate) fn decode_frame(
        src: &mut BytesMut,
        admission: Option<&PayloadAdmission>,
    ) -> Result<Option<InboundFrame>, ConnectionError> {
        if src.len() < 4 {
            return Ok(None);
        }
        let message_size = (src.as_ref().get_u32() as usize)
            .checked_add(4)
            .ok_or_else(|| ConnectionError::Decoding("Pulsar frame length overflow".into()))?;
        if src.len() < message_size {
            return Ok(None);
        }
        let (body, command_frame) = command_frame(&src[..message_size]).map_err(|error| {
            ConnectionError::Decoding(format!("Error decoding command frame: {error:?}"))
        })?;
        let command_owner = if let Some(admit) = admission {
            let capacity = command_capacity::capacity(command_frame.command)?;
            if capacity == 0 {
                None
            } else {
                Some(admit(capacity)?)
            }
        } else {
            None
        };
        let command = BaseCommand::decode(command_frame.command)?;
        let mut metadata_owner = None;
        let payload = if body.is_empty() {
            None
        } else {
            let (data, frame) = payload_frame(body).map_err(|error| {
                ConnectionError::Decoding(format!("Error decoding payload frame: {error:?}"))
            })?;
            if let Some(admit) = admission {
                let capacity = payload_metadata_capacity(frame.metadata)?;
                validate_payload_checksum(body, frame.checksum)?;
                metadata_owner = Some(admit(capacity)?);
            }
            let metadata = Metadata::decode(frame.metadata)?;
            if admission.is_none() {
                validate_payload_checksum(body, frame.checksum)?;
            }
            let data_owner = admission.map(|admit| admit(data.len())).transpose()?;
            let mut backing = Vec::new();
            backing
                .try_reserve_exact(data.len())
                .map_err(|_| std::io::Error::from(std::io::ErrorKind::OutOfMemory))?;
            if backing.capacity() != data.len() {
                return Err(std::io::Error::from(std::io::ErrorKind::OutOfMemory).into());
            }
            backing.extend_from_slice(data);
            Some(Payload {
                metadata,
                data: backing,
                data_owner,
            })
        };
        src.advance(message_size);
        Ok(Some(InboundFrame {
            message: Message { command, payload },
            metadata_owner,
            command_owner,
        }))
    }
}

fn validate_payload_checksum(body: &[u8], checksum: u32) -> Result<(), ConnectionError> {
    // The CRC covers the original metadata length, metadata and payload bytes.
    if CRC_CASTAGNOLI.checksum(&body[6..]) != checksum {
        return Err(ConnectionError::Decoding(
            "Checksum mismatch, invalid payload".into(),
        ));
    }
    Ok(())
}

#[cfg(any(feature = "tokio-runtime", feature = "tokio-rustls-runtime-aws-lc-rs",))]
impl tokio_util::codec::Encoder<Message> for Codec {
    type Error = ConnectionError;

    #[cfg_attr(feature = "telemetry", tracing::instrument(skip_all))]
    fn encode(&mut self, item: Message, dst: &mut BytesMut) -> Result<(), ConnectionError> {
        let frame = item.frame();
        let layout = FrameLayout::new(frame)?;
        dst.reserve(layout.len);
        Self::encode_frame(frame, layout, dst)
    }
}

#[cfg(any(feature = "tokio-runtime", feature = "tokio-rustls-runtime-aws-lc-rs",))]
impl tokio_util::codec::Decoder for Codec {
    type Item = Message;
    type Error = ConnectionError;

    #[cfg_attr(feature = "telemetry", tracing::instrument(skip_all))]
    fn decode(&mut self, src: &mut BytesMut) -> Result<Option<Message>, ConnectionError> {
        Ok(Self::decode_frame(src, None)?
            .map(|frame| frame.with_message(|message, _owner| message)))
    }
}

#[cfg(any(
    feature = "async-std-runtime",
    feature = "async-std-rustls-runtime-aws-lc-rs",
))]
impl asynchronous_codec::Encoder for Codec {
    type Item<'a> = Message;
    type Error = ConnectionError;

    #[cfg_attr(feature = "telemetry", tracing::instrument(skip_all))]
    fn encode(&mut self, item: Message, dst: &mut BytesMut) -> Result<(), ConnectionError> {
        let frame = item.frame();
        let layout = FrameLayout::new(frame)?;
        dst.reserve(layout.len);
        Self::encode_frame(frame, layout, dst)
    }
}

#[cfg(any(
    feature = "async-std-runtime",
    feature = "async-std-rustls-runtime-aws-lc-rs",
))]
impl asynchronous_codec::Decoder for Codec {
    type Item = Message;
    type Error = ConnectionError;

    #[cfg_attr(feature = "telemetry", tracing::instrument(skip_all))]
    fn decode(&mut self, src: &mut BytesMut) -> Result<Option<Message>, ConnectionError> {
        Ok(Self::decode_frame(src, None)?
            .map(|frame| frame.with_message(|message, _owner| message)))
    }
}

/// message payload
#[derive(Debug, Clone)]
pub struct Payload {
    /// message metadata added by Pulsar
    pub metadata: Metadata,
    /// raw message data
    pub data: Vec<u8>,
    /// Opaque original application-data capacity, never encoded into Pulsar metadata.
    /// Retained with the decoded payload; outgoing producer data uses its own shared backing.
    pub data_owner: Option<bytes::Bytes>,
}

struct CommandFrame<'a> {
    #[allow(dead_code)]
    total_size: u32,
    #[allow(dead_code)]
    command_size: u32,
    command: &'a [u8],
}

#[cfg_attr(feature = "telemetry", tracing::instrument(skip_all))]
fn command_frame<'a>(i: &'a [u8]) -> IResult<&'a [u8], CommandFrame<'a>> {
    let (i, total_size) = be_u32(i)?;
    let (i, command_size) = be_u32(i)?;
    let (i, command) = take(command_size)(i)?;

    Ok((
        i,
        CommandFrame {
            total_size,
            command_size,
            command,
        },
    ))
}

struct PayloadFrame<'a> {
    #[allow(dead_code)]
    magic_number: u16,
    #[allow(dead_code)]
    checksum: u32,
    metadata: &'a [u8],
}

#[cfg_attr(feature = "telemetry", tracing::instrument(skip_all))]
fn payload_frame<'a>(i: &'a [u8]) -> IResult<&'a [u8], PayloadFrame<'a>> {
    let (i, magic_number) = be_u16(i)?;
    let (i, checksum) = be_u32(i)?;
    let (i, metadata_size) = be_u32(i)?;
    let (i, metadata) = take(metadata_size)(i)?;

    Ok((
        i,
        PayloadFrame {
            magic_number,
            checksum,
            metadata,
        },
    ))
}

pub(crate) struct BatchedMessage {
    pub metadata: SingleMessageMetadata,
    pub payload: Vec<u8>,
}

fn batch_metadata_frame(input: &[u8]) -> IResult<&[u8], &[u8]> {
    let (input, length) = be_u32(input)?;
    take(length)(input)
}

/// The projected property has no fields or storage. Prost still validates its wire extent.
#[derive(Clone, PartialEq, prost::Message)]
struct CountedProperty {}

const _: () = assert!(std::mem::size_of::<CountedProperty>() == 0);

#[derive(Clone, PartialEq, prost::Message)]
struct BatchMemberProjection {
    #[prost(message, repeated, tag = "1")]
    properties: Vec<CountedProperty>,
    #[prost(int32, required, tag = "3")]
    payload_size: i32,
}

fn metadata_vec_growth_peak<T>(count: usize) -> Option<usize> {
    if count == 0 {
        return Some(0);
    }
    // Pinned Rust grows these element types by doubling, with an initial
    // minimum of four. Include the old and replacement allocations.
    count
        .checked_mul(3)?
        .max(4)
        .checked_mul(std::mem::size_of::<T>())
}

#[derive(Clone, PartialEq, prost::Message)]
struct EncryptionProjection {
    #[prost(message, repeated, tag = "3")]
    properties: Vec<CountedProperty>,
}

/// Count heap-bearing repeated fields without allocating their protobuf values.
fn payload_metadata_capacity(mut wire: &[u8]) -> Result<usize, ConnectionError> {
    let overflow = || std::io::Error::from(std::io::ErrorKind::OutOfMemory);
    // Scalar strings and byte buffers share the pinned Prost/Rust growth bound.
    let mut bytes = wire.len().checked_mul(8).ok_or_else(overflow)?;
    let mut properties = 0;
    let mut targets = 0;
    let mut keys = 0;
    while !wire.is_empty() {
        let (tag, kind) = decode_key(&mut wire)?;
        match (tag, kind) {
            (4, WireType::LengthDelimited) => properties += 1,
            (7, WireType::LengthDelimited) => targets += 1,
            (13, WireType::LengthDelimited) => {
                keys += 1;
                let size = usize::try_from(decode_varint(&mut wire)?).map_err(|_| {
                    ConnectionError::Decoding("invalid encryption metadata extent".into())
                })?;
                let entry = wire.get(..size).ok_or_else(|| {
                    ConnectionError::Decoding("invalid encryption metadata extent".into())
                })?;
                wire = &wire[size..];
                let projected = EncryptionProjection::decode(entry)?;
                bytes = bytes
                    .checked_add(
                        metadata_vec_growth_peak::<KeyValue>(projected.properties.len())
                            .ok_or_else(overflow)?,
                    )
                    .ok_or_else(overflow)?;
                continue;
            }
            _ => {}
        }
        skip_field(kind, tag, &mut wire, DecodeContext::default())?;
    }
    for capacity in [
        metadata_vec_growth_peak::<KeyValue>(properties),
        metadata_vec_growth_peak::<String>(targets),
        metadata_vec_growth_peak::<EncryptionKeys>(keys),
    ] {
        bytes = bytes
            .checked_add(capacity.ok_or_else(overflow)?)
            .ok_or_else(overflow)?;
    }
    Ok(bytes)
}

/// Bound member metadata decoding before the full Prost messages or parser vector allocate.
pub(crate) fn batch_metadata_capacity(
    count: u32,
    mut body: &[u8],
) -> Result<usize, ConnectionError> {
    let overflow = || std::io::Error::from(std::io::ErrorKind::OutOfMemory);
    let mut bytes =
        metadata_vec_growth_peak::<BatchedMessage>(count as usize).ok_or_else(overflow)?;
    for _ in 0..count {
        let (input, wire) = batch_metadata_frame(body)
            .map_err(|_| ConnectionError::Decoding("invalid batch metadata extent".into()))?;
        let member = BatchMemberProjection::decode(wire)?;
        let size = usize::try_from(member.payload_size)
            .map_err(|_| ConnectionError::Decoding("invalid batch member payload size".into()))?;
        body = input.get(size..).ok_or_else(|| {
            ConnectionError::Decoding("invalid batch member payload extent".into())
        })?;
        // The span excludes application data. The factor covers the pinned
        // string/byte vector growth, temporary byte copy, and minimum capacity.
        let scalar_backing = wire.len().checked_mul(8).ok_or_else(overflow)?;
        let property_backing =
            metadata_vec_growth_peak::<KeyValue>(member.properties.len()).ok_or_else(overflow)?;
        bytes = bytes
            .checked_add(scalar_backing)
            .and_then(|bytes| bytes.checked_add(property_backing))
            .ok_or_else(overflow)?;
    }
    Ok(bytes)
}

#[cfg_attr(feature = "telemetry", tracing::instrument(skip_all))]
fn batched_message(i: &[u8]) -> IResult<&[u8], BatchedMessage> {
    let (i, metadata) = verify(
        map_res(batch_metadata_frame, SingleMessageMetadata::decode),
        // payload_size is defined as i32 in protobuf
        |metadata| metadata.payload_size >= 0,
    )(i)?;

    let (i, payload) = take(metadata.payload_size as u32)(i)?;

    Ok((
        i,
        BatchedMessage {
            metadata,
            payload: payload.to_vec(),
        },
    ))
}

#[cfg_attr(feature = "telemetry", tracing::instrument(skip_all))]
pub(crate) fn parse_batched_message(
    count: u32,
    payload: &[u8],
) -> Result<Vec<BatchedMessage>, ConnectionError> {
    let (_, result) =
        nom::multi::count(batched_message, count as usize)(payload).map_err(|err| {
            ConnectionError::Decoding(format!("Error decoding batched messages: {err:?}"))
        })?;
    Ok(result)
}

impl BatchedMessage {
    #[cfg_attr(feature = "telemetry", tracing::instrument(skip_all))]
    pub(crate) fn serialize(&self, w: &mut Vec<u8>) {
        w.put_u32(self.metadata.encoded_len() as u32);
        let _ = self.metadata.encode(w);
        w.put_slice(&self.payload);
    }
}

pub mod proto {
    #![allow(clippy::all)]
    include!(concat!(env!("OUT_DIR"), "/pulsar.proto.rs"));

    //trait implementations used in Consumer::unacked_messages
    impl Eq for MessageIdData {}

    impl std::hash::Hash for MessageIdData {
        #[cfg_attr(feature = "telemetry", tracing::instrument(skip_all))]
        fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
            self.ledger_id.hash(state);
            self.entry_id.hash(state);
            self.partition.hash(state);
            self.batch_index.hash(state);
            self.ack_set.hash(state);
            self.batch_size.hash(state);
        }
    }

    pub fn client_version() -> String {
        format!("{}-v{}", "pulsar-rs", env!("CARGO_PKG_VERSION"))
    }
}

impl From<prost::EncodeError> for ConnectionError {
    #[cfg_attr(feature = "telemetry", tracing::instrument(skip_all))]
    fn from(e: prost::EncodeError) -> Self {
        ConnectionError::Encoding(e.to_string())
    }
}

impl From<prost::DecodeError> for ConnectionError {
    #[cfg_attr(feature = "telemetry", tracing::instrument(skip_all))]
    fn from(e: prost::DecodeError) -> Self {
        ConnectionError::Decoding(e.to_string())
    }
}

#[cfg(test)]
mod tests {
    use bytes::BytesMut;
    use tokio_util::codec::{Decoder, Encoder};

    use crate::{
        connection::RequestKey,
        message::{
            proto::{BaseCommand, CommandSendError, ServerError},
            Codec, Message,
        },
    };

    #[test]
    fn send_persistence_error_is_handled_as_producer_close() {
        let send_error = |error: ServerError| Message {
            command: BaseCommand {
                send_error: Some(CommandSendError {
                    producer_id: 1,
                    sequence_id: 2,
                    error: error as i32,
                    message: "fenced".to_string(),
                }),
                ..Default::default()
            },
            payload: None,
        };
        assert_eq!(
            send_error(ServerError::PersistenceError).request_key(),
            Some(RequestKey::CloseProducer { producer_id: 1 })
        );
        assert_eq!(
            send_error(ServerError::NotAllowedError).request_key(),
            Some(RequestKey::ProducerSend {
                producer_id: 1,
                sequence_id: 2
            })
        );
    }

    #[test]
    fn parse_simple_command() {
        let input: &[u8] = &[
            0, 0, 0, 34, 0, 0, 0, 30, 8, 2, 18, 26, 10, 16, 112, 117, 108, 115, 97, 114, 45, 114,
            115, 45, 118, 54, 46, 48, 46, 48, 32, 12, 42, 4, 110, 111, 110, 101,
        ];

        let message = Codec.decode(&mut input.into()).unwrap().unwrap();

        {
            let connect = message.command.connect.as_ref().unwrap();
            assert_eq!(connect.client_version, "pulsar-rs-v6.0.0");
            assert_eq!(connect.auth_method_name.as_ref().unwrap(), "none");
            assert_eq!(connect.protocol_version.as_ref().unwrap(), &12);
        }

        let mut output = BytesMut::with_capacity(38);
        Codec.encode(message, &mut output).unwrap();
        assert_eq!(&output, input);
    }

    #[test]
    fn parse_payload_command() {
        let input: &[u8] = &[
            0x00, 0x00, 0x00, 0x3D, 0x00, 0x00, 0x00, 0x08, 0x08, 0x06, 0x32, 0x04, 0x08, 0x00,
            0x10, 0x08, 0x0E, 0x01, 0x42, 0x83, 0x54, 0xB5, 0x00, 0x00, 0x00, 0x19, 0x0A, 0x0E,
            0x73, 0x74, 0x61, 0x6E, 0x64, 0x61, 0x6C, 0x6F, 0x6E, 0x65, 0x2D, 0x30, 0x2D, 0x33,
            0x10, 0x08, 0x18, 0xBE, 0xC0, 0xFC, 0x84, 0xD2, 0x2C, 0x68, 0x65, 0x6C, 0x6C, 0x6F,
            0x2D, 0x70, 0x75, 0x6C, 0x73, 0x61, 0x72, 0x2D, 0x38,
        ];

        let message = Codec.decode(&mut input.into()).unwrap().unwrap();
        {
            let send = message.command.send.as_ref().unwrap();
            assert_eq!(send.producer_id, 0);
            assert_eq!(send.sequence_id, 8);
        }

        {
            let payload = message.payload.as_ref().unwrap();
            assert_eq!(payload.metadata.producer_name, "standalone-0-3");
            assert_eq!(payload.metadata.sequence_id, 8);
            assert_eq!(payload.metadata.publish_time, 1533850624062);
        }

        let mut output = BytesMut::with_capacity(65);
        Codec.encode(message, &mut output).unwrap();
        assert_eq!(&output, input);
    }
}
