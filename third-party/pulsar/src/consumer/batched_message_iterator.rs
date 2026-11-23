use crate::{
    error::ConnectionError,
    executor::PayloadAdmission,
    message::{
        batch_metadata_capacity, combine_payload_owners, parse_batched_message,
        proto::MessageIdData, BackingMeasure, BatchedMessage, InboundPayload, Metadata,
    },
    Payload,
};

use bytes::Bytes;
use std::{io, mem::size_of};

fn message_id_clone_capacity(id: &MessageIdData) -> Option<usize> {
    let mut bytes = 0usize;
    let mut current = id;
    loop {
        let MessageIdData {
            ledger_id: _,
            entry_id: _,
            partition: _,
            batch_index: _,
            ack_set,
            batch_size: _,
            first_chunk_message_id,
        } = current;
        bytes = bytes.checked_add(ack_set.len().checked_mul(size_of::<i64>())?)?;
        let Some(nested) = first_chunk_message_id.as_deref() else {
            return Some(bytes);
        };
        bytes = bytes.checked_add(size_of::<MessageIdData>())?;
        current = nested;
    }
}

pub struct BatchedMessageIterator {
    messages: std::vec::IntoIter<BatchedMessage>,
    message_id: MessageIdData,
    metadata: Metadata,
    total_messages: u32,
    current_index: u32,
    /// Shared original responsibility follows every expanded source view.
    data_owner: Option<Bytes>,
    _envelope_metadata_owner: Option<Bytes>,
}

impl BatchedMessageIterator {
    #[cfg_attr(feature = "telemetry", tracing::instrument(skip_all))]
    pub(crate) fn new(
        message_id: MessageIdData,
        mut inbound: InboundPayload,
        admission: Option<&PayloadAdmission>,
    ) -> Result<Self, ConnectionError> {
        let payload = &mut inbound.payload;
        let count = payload
            .metadata
            .num_messages_in_batch
            .filter(|count| *count > 0)
            .ok_or_else(|| ConnectionError::Decoding("invalid batch message count".into()))?;
        // These fields always come from SingleMessageMetadata.
        payload.metadata.properties = Vec::new();
        payload.metadata.partition_key = None;
        payload.metadata.ordering_key = None;
        // Member payload bytes cannot exceed the complete decoded batch body.
        let member_owner = if let Some(admit) = admission {
            let data = admit(payload.data.len())?;
            let overflow = || io::Error::from(io::ErrorKind::OutOfMemory);
            let copies = payload
                .metadata
                .heap_bytes(BackingMeasure::Cloned)
                .and_then(|bytes| bytes.checked_add(message_id_clone_capacity(&message_id)?))
                .and_then(|bytes| bytes.checked_mul(count as usize))
                .ok_or_else(overflow)?;
            let decoded = batch_metadata_capacity(count as u32, &payload.data)?;
            let metadata = admit(decoded.checked_add(copies).ok_or_else(overflow)?)?;
            combine_payload_owners(Some(data), Some(metadata))
        } else {
            None
        };
        let messages = parse_batched_message(count as u32, &payload.data)?;
        let InboundPayload {
            payload:
                Payload {
                    metadata,
                    data,
                    data_owner,
                },
            metadata_owner,
        } = inbound;
        drop(data);
        Ok(Self {
            messages: messages.into_iter(),
            message_id,
            metadata,
            total_messages: count as u32,
            current_index: 0,
            data_owner: member_owner.or(data_owner),
            _envelope_metadata_owner: metadata_owner,
        })
    }
}

impl Iterator for BatchedMessageIterator {
    type Item = (MessageIdData, Payload);

    #[cfg_attr(feature = "telemetry", tracing::instrument(skip_all))]
    fn next(&mut self) -> Option<Self::Item> {
        let remaining = self.total_messages - self.current_index;
        if remaining == 0 {
            return None;
        }
        let index = self.current_index;
        self.current_index += 1;
        if let Some(batched_message) = self.messages.next() {
            let id = MessageIdData {
                batch_index: Some(index as i32),
                ..self.message_id.clone()
            };

            let metadata = Metadata {
                properties: batched_message.metadata.properties,
                partition_key: batched_message.metadata.partition_key,
                partition_key_b64_encoded: batched_message.metadata.partition_key_b64_encoded,
                ordering_key: batched_message.metadata.ordering_key,
                event_time: batched_message.metadata.event_time,
                ..self.metadata.clone()
            };

            let payload = Payload {
                metadata,
                data: batched_message.payload,
                data_owner: self.data_owner.clone(),
            };

            Some((id, payload))
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::message::proto::SingleMessageMetadata;

    #[test]
    fn per_message_b64_flag_not_taken_from_batch_envelope() {
        let messages = [
            BatchedMessage {
                metadata: SingleMessageMetadata {
                    partition_key: Some("plain-key".into()),
                    partition_key_b64_encoded: Some(false),
                    payload_size: 1,
                    ..Default::default()
                },
                payload: b"a".to_vec(),
            },
            BatchedMessage {
                metadata: SingleMessageMetadata {
                    partition_key: Some("YmluYXJ5".into()),
                    partition_key_b64_encoded: Some(true),
                    payload_size: 1,
                    ..Default::default()
                },
                payload: b"b".to_vec(),
            },
        ];

        let mut data = Vec::new();
        for message in &messages {
            message.serialize(&mut data);
        }

        // Envelope flag deliberately disagrees with the first message. Before the
        // fix, `..self.metadata.clone()` leaked this onto every batch member.
        let payload = Payload {
            metadata: Metadata {
                producer_name: "test".into(),
                sequence_id: 0,
                publish_time: 0,
                num_messages_in_batch: Some(2),
                partition_key_b64_encoded: Some(true),
                ..Default::default()
            },
            data,
            data_owner: None,
        };

        let expanded: Vec<_> = BatchedMessageIterator::new(
            MessageIdData {
                ledger_id: 1,
                entry_id: 2,
                ..Default::default()
            },
            payload.into(),
            None,
        )
        .unwrap()
        .collect();

        assert_eq!(expanded.len(), 2);
        assert_eq!(
            expanded[0].1.metadata.partition_key.as_deref(),
            Some("plain-key")
        );
        assert_eq!(
            expanded[0].1.metadata.partition_key_b64_encoded,
            Some(false),
            "per-message flag must win over the batch envelope"
        );
        assert_eq!(expanded[1].1.metadata.partition_key_b64_encoded, Some(true));
    }

    #[test]
    fn batch_replacement_admits_while_source_is_live_and_holds_last_member(
    ) -> Result<(), Box<dyn std::error::Error>> {
        use std::sync::{
            atomic::{AtomicBool, Ordering},
            Arc,
        };
        struct Retired(Arc<AtomicBool>);
        impl AsRef<[u8]> for Retired {
            fn as_ref(&self) -> &[u8] {
                &[0]
            }
        }
        impl Drop for Retired {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }
        let old = Arc::new(AtomicBool::new(false));
        let members = Arc::new(AtomicBool::new(false));
        let metadata = Arc::new(AtomicBool::new(false));
        let envelope = Arc::new(AtomicBool::new(false));
        let mut data = Vec::new();
        for byte in *b"ab" {
            BatchedMessage {
                metadata: SingleMessageMetadata {
                    payload_size: 1,
                    ..Default::default()
                },
                payload: vec![byte],
            }
            .serialize(&mut data);
        }
        let capacity = data.len();
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let requests = Arc::clone(&calls);
        let original = Arc::clone(&old);
        let replacement = Arc::clone(&members);
        let metadata_replacement = Arc::clone(&metadata);
        let admission: PayloadAdmission = Arc::new(move |requested| {
            let released = match requests.fetch_add(1, Ordering::SeqCst) {
                0 => {
                    assert_eq!(requested, capacity);
                    &replacement
                }
                1 => {
                    assert!(requested > capacity);
                    &metadata_replacement
                }
                _ => panic!("unexpected additional batch reservation"),
            };
            assert!(!original.load(Ordering::SeqCst));
            Ok(bytes::Bytes::from_owner(Retired(Arc::clone(released))))
        });
        let mut split = BatchedMessageIterator::new(
            MessageIdData {
                ledger_id: 1,
                entry_id: 1,
                ..Default::default()
            },
            InboundPayload {
                payload: Payload {
                    metadata: Metadata {
                        num_messages_in_batch: Some(2),
                        ..Default::default()
                    },
                    data,
                    data_owner: Some(Bytes::from_owner(Retired(Arc::clone(&old)))),
                },
                metadata_owner: Some(Bytes::from_owner(Retired(Arc::clone(&envelope)))),
            },
            Some(&admission),
        )?;
        assert!(old.load(Ordering::SeqCst));
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        let (_, first) = split.next().ok_or("first member")?;
        let (_, last) = split.next().ok_or("last member")?;
        assert_eq!(first.data, b"a");
        assert_eq!(last.data, b"b");
        assert!(!envelope.load(Ordering::SeqCst));
        drop(split);
        assert!(envelope.load(Ordering::SeqCst));
        drop(first);
        assert!(!members.load(Ordering::SeqCst));
        assert!(!metadata.load(Ordering::SeqCst));
        drop(last);
        assert!(members.load(Ordering::SeqCst));
        assert!(metadata.load(Ordering::SeqCst));
        Ok(())
    }
    #[test]
    fn batch_metadata_pressure_refuses_expansion_when_body_credit_fits(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut data = Vec::new();
        for byte in *b"ab" {
            BatchedMessage {
                metadata: SingleMessageMetadata {
                    payload_size: 1,
                    properties: vec![crate::proto::KeyValue {
                        key: "status".into(),
                        value: "ready".into(),
                    }],
                    ..Default::default()
                },
                payload: vec![byte],
            }
            .serialize(&mut data);
        }
        let body_capacity = data.len();
        let admission: PayloadAdmission = std::sync::Arc::new(move |requested| {
            if requested <= body_capacity {
                Ok(bytes::Bytes::from_static(b"body"))
            } else {
                Err(std::io::ErrorKind::OutOfMemory.into())
            }
        });
        let result = BatchedMessageIterator::new(
            MessageIdData {
                ledger_id: 1,
                entry_id: 2,
                ..Default::default()
            },
            Payload {
                metadata: Metadata {
                    producer_name: "producer".repeat(128),
                    num_messages_in_batch: Some(2),
                    ..Default::default()
                },
                data,
                data_owner: None,
            }
            .into(),
            Some(&admission),
        );
        assert!(
            matches!(result, Err(ConnectionError::Io(error)) if error.kind() == std::io::ErrorKind::OutOfMemory),
            "batch metadata must be admitted before expansion"
        );
        Ok(())
    }
}
