//! Source-bound native framed work capacity, admitted before any network poll.

use super::{config::CommunicationConfig, incoming::MessageInput};
use ng_gateway_runtime::{
    admission::{ByteBudget, ByteLease},
    allocation::BackingOwner,
};
use ng_gateway_sdk::{
    error::{NorthwardError, NorthwardResult},
    mqtt::router::MessageContext,
};
use rumqttc::{
    MqttOptions, Packet, PersistedIncomingQos2, PersistedRequest, Publish, SubscribeFilter,
};
use std::{io::ErrorKind, mem::size_of};

/// Work capacity for rumqttc-v4-next 0.34 / tokio-util 0.7.20 / bytes 1.12.1.
///
/// This covers framed data and public decoded packet storage, not private allocator
/// metadata, allocation slack, TLS/provider state or kernel buffers. It reserves
/// capacity in the original domain without pretending to measure native allocations.
pub(crate) struct IoCapacity {
    frame_backing_bytes: usize,
    incoming_packet_bytes: usize,
    _credit: ByteLease,
}

impl IoCapacity {
    /// Admit buffers, batch-retained frames and one packet decode before first I/O.
    pub(crate) fn admit(
        original: &ByteBudget,
        config: &CommunicationConfig,
        options: &mut MqttOptions,
    ) -> NorthwardResult<Self> {
        // Framed starts both buffers at 8192 bytes; feed flushes at that boundary.
        const FRAMED_INITIAL: usize = 8192;
        let incoming = config.max_incoming_packet_bytes;
        let outgoing = config.outgoing_packet_bytes()?;
        let frame = incoming.checked_add(5).ok_or_else(capacity_error)?;
        // Decode precedes each read. A partial frame is at most `frame` bytes.
        // BytesMut's offset reclaim and Vec doubling bound a backing by 4*base;
        // another factor two covers growth with old and new allocations alive.
        let frame_backing_bytes = frame
            .max(FRAMED_INITIAL)
            .checked_mul(8)
            .ok_or_else(capacity_error)?;
        // Keep the official adaptive batch, including its public configured upper
        // bound. Pending-request fairness can only reduce this bound to sixteen.
        let batch = if options.read_batch_size() == 0 {
            options
                .max_request_batch()
                .max(1)
                .max(usize::from(options.inflight()) / 2)
                .max(8)
        } else {
            options.read_batch_size()
        }
        .clamp(1, 128);
        let read = frame_backing_bytes
            .checked_mul(batch + 2)
            .ok_or_else(capacity_error)?;
        // Before feed, buffered data is below 8192. An unreclaimed write offset
        // is also below that boundary; include geometric growth and copy overlap.
        let write = outgoing
            .checked_add(2 * FRAMED_INITIAL)
            .and_then(|bytes| bytes.checked_mul(8))
            .ok_or_else(capacity_error)?;
        // Unexpected CONNECT/SUBSCRIBE/UNSUBSCRIBE can allocate public strings or
        // vector cells during decode before the client state rejects the packet.
        // Each element consumes wire bytes; four geometric cells plus old/new
        // overlap and eight byte extents conservatively cover one decoded packet.
        let decoded_unit = size_of::<Packet>()
            .max(size_of::<String>())
            .max(size_of::<SubscribeFilter>())
            .checked_mul(8)
            .and_then(|bytes| bytes.checked_add(8))
            .ok_or_else(capacity_error)?;
        let decoded = frame.checked_mul(decoded_unit).ok_or_else(capacity_error)?;
        let checkpoint = if options.session_store().is_some() && !config.clean_session {
            // One sequential native snapshot: one exact to_vec copy per retained
            // topic/payload, geometric public replay/control slots, all incoming
            // QoS2 identifiers and client-id copies. Fresh controls are admitted
            // only after a recovered subscription drains, so at most one remains.
            let slots = usize::from(options.inflight());
            let content = if config.qos == 0 { 0 } else { outgoing };
            slots
                .checked_mul(
                    content
                        .checked_add(8 * size_of::<PersistedRequest>())
                        .ok_or_else(capacity_error)?,
                )
                .and_then(|bytes| {
                    bytes
                        .checked_add(8 * usize::from(u16::MAX) * size_of::<PersistedIncomingQos2>())
                })
                .and_then(|bytes| bytes.checked_add(4 * usize::from(u16::MAX) + 8 * 4 * 128))
                .ok_or_else(capacity_error)?
        } else {
            0
        };
        let bytes = read
            .checked_add(write)
            .and_then(|bytes| bytes.checked_add(decoded))
            .and_then(|bytes| bytes.checked_add(checkpoint))
            .ok_or_else(capacity_error)?;
        let mut credit = ByteLease::new(original.clone());
        if !credit.grow(bytes) {
            return Err(capacity_error());
        }
        // Fixtures and production both use the same admitted wire limits. Do not
        // mutate inflight after EventLoop state construction or alter batching.
        options.set_max_packet_size(incoming, outgoing);
        Ok(Self {
            frame_backing_bytes,
            incoming_packet_bytes: incoming,
            _credit: credit,
        })
    }

    /// Transfer a frame out of the bounded native batch into its actual route owner.
    pub(crate) fn receive(
        &self,
        original: &ByteBudget,
        message: Publish,
    ) -> NorthwardResult<BackingOwner<Publish, MessageContext>> {
        let topic =
            std::str::from_utf8(&message.topic).map_err(|error| NorthwardError::MqttError {
                reason: error.to_string(),
            })?;
        let context = MessageInput::reserve(
            original,
            topic,
            &message.payload,
            self.incoming_packet_bytes,
        )?;
        context
            .receiving
            .grow(self.frame_backing_bytes)
            .map_err(|error| NorthwardError::MemoryAdmission { kind: error.kind() })?;
        Ok(BackingOwner::new(message, context))
    }
}

fn capacity_error() -> NorthwardError {
    NorthwardError::MemoryAdmission {
        kind: ErrorKind::OutOfMemory,
    }
}
