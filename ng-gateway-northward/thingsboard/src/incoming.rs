//! Original-domain admission for one actual ThingsBoard handler input and decoded command.

use ng_gateway_models::broker::BrokerPosition;
use ng_gateway_sdk::{
    admission::{ByteBudget, ByteLease, DataLease},
    allocation::Shared,
    error::{NorthwardError, NorthwardResult},
    mqtt::router::MessageContext,
    northward::model::Command,
};

use serde_json::Value;
use std::{io::ErrorKind as StdErrorKind, mem::size_of, time::Instant};

/// One admitted raw input; its decoded-work reservation transfers to Command and replies.
pub(crate) struct MessageInput {
    /// Issued by the session only for an eligible reliable control.
    pub position: Option<BrokerPosition>,
    pub retained: bool,
    /// Owned topic, allocated only after complete work admission.
    pub topic: String,
    /// Owned raw body, allocated only after complete work admission.
    pub payload: Vec<u8>,
    /// Original monotonic ingress instant, never reset by handler or queue waits.
    pub received_at: Instant,
    /// Conservative decoded-work capacity in the exact original host domain.
    pub receiving: Shared<DataLease>,
}

impl MessageInput {
    /// Reserve raw/scratch and at most two decoded representations before copying or parsing.
    ///
    /// Every JSON value/key needs at least one wire byte. Four public Value/String
    /// slots per byte cover geometric array capacity including old-plus-new storage;
    /// two representations cover the existing point-intent projection. Eight byte
    /// extents cover raw input, string/number data, parser scratch and their peaks.
    /// B-tree indices and other private parser controls remain count-bounded unknown
    /// infrastructure, not exact allocation measurements. This is a work reservation.
    pub(crate) fn reserve(
        original: &ByteBudget,
        topic: &str,
        payload: &[u8],
        max_wire_bytes: usize,
    ) -> NorthwardResult<MessageContext> {
        let received_at = Instant::now();
        if payload
            .len()
            .checked_add(topic.len())
            .is_none_or(|bytes| bytes > max_wire_bytes)
        {
            return Err(NorthwardError::InvalidMessageFormat {
                reason: "ThingsBoard handler input exceeds configured frame body bound".into(),
            });
        }
        let per_byte = size_of::<Value>()
            .checked_add(size_of::<String>())
            .and_then(|bytes| bytes.checked_mul(8))
            .and_then(|bytes| bytes.checked_add(8));
        let bytes = per_byte
            .and_then(|unit| payload.len().checked_mul(unit))
            .and_then(|bytes| {
                topic
                    .len()
                    .checked_mul(4)
                    .and_then(|topic| bytes.checked_add(topic))
            })
            .and_then(|bytes| {
                bytes.checked_add(
                    size_of::<Command>()
                        + 4 * size_of::<Value>()
                        + "pointKeyvaluegateway-2147483648".len(),
                )
            })
            .ok_or(NorthwardError::MemoryAdmission {
                kind: StdErrorKind::OutOfMemory,
            })?;
        let receiving = Shared::try_new(original, || {
            DataLease::from(ByteLease::new(original.clone()))
        })
        .map_err(|error| NorthwardError::MemoryAdmission { kind: error.kind() })?;
        receiving
            .grow(bytes)
            .map_err(|error| NorthwardError::MemoryAdmission { kind: error.kind() })?;
        Ok(MessageContext {
            position: None,
            retained: false,
            receiving,
            received_at,
        })
    }

    /// Copy raw data only after the session supplied its already admitted original context.
    pub(crate) fn new(context: MessageContext, topic: &str, bytes: &[u8]) -> NorthwardResult<Self> {
        let mut owned_topic = String::new();
        owned_topic.try_reserve_exact(topic.len()).map_err(|_| {
            NorthwardError::MemoryAdmission {
                kind: StdErrorKind::OutOfMemory,
            }
        })?;
        owned_topic.push_str(topic);
        let mut payload = Vec::new();
        payload
            .try_reserve_exact(bytes.len())
            .map_err(|_| NorthwardError::MemoryAdmission {
                kind: StdErrorKind::OutOfMemory,
            })?;
        payload.extend_from_slice(bytes);
        Ok(Self {
            position: context.position,
            retained: context.retained,
            topic: owned_topic,
            payload,
            received_at: context.received_at,
            receiving: context.receiving,
        })
    }
}
