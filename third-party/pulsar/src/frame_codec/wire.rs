use super::FrameCodec;
use crate::{error::ConnectionError, executor::PayloadAdmission, message::OutboundFrame};
use bytes::{Bytes, BytesMut};
use std::io;
use tokio_util::codec::{Framed, FramedParts};

// The pinned Framed::from_parts grows either buffer below this capacity.
const INITIAL_CAPACITY: usize = 8192;

pub(super) struct WireBuffers {
    pub(super) read: WireCapacity,
    pub(super) write: WireCapacity,
}

pub(super) struct WireCapacity {
    capacity: usize,
    _credit: Bytes,
}

// Drop the actual buffer before returning its credit on a failed construction.
struct AdmittedBuffer {
    data: BytesMut,
    capacity: WireCapacity,
}

impl AdmittedBuffer {
    fn new(admission: &PayloadAdmission, capacity: usize, data: &[u8]) -> io::Result<Self> {
        let credit = admission(capacity)?;
        let mut allocation = Vec::new();
        allocation
            .try_reserve_exact(capacity)
            .map_err(io::Error::other)?;
        if allocation.capacity() != capacity {
            return Err(io::Error::other(
                "unexpected Pulsar wire allocation capacity",
            ));
        }
        allocation.extend_from_slice(data);
        let data = Bytes::from(allocation)
            .try_into_mut()
            .map_err(|_| io::Error::other("Pulsar wire allocation is not uniquely owned"))?;
        if data.capacity() != capacity {
            return Err(io::Error::other("unexpected Pulsar wire buffer capacity"));
        }
        Ok(Self {
            data,
            capacity: WireCapacity {
                capacity,
                _credit: credit,
            },
        })
    }
}

impl WireCapacity {
    pub(super) fn ensure(
        &mut self,
        buffer: &mut BytesMut,
        additional: usize,
        maximum: usize,
        admission: &PayloadAdmission,
    ) -> io::Result<()> {
        if buffer.try_reclaim(additional) {
            return Ok(());
        }
        let required = buffer
            .len()
            .checked_add(additional)
            .filter(|required| *required <= maximum)
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "Pulsar wire buffer exceeds frame capacity",
                )
            })?;
        let capacity = self.capacity.saturating_mul(2).max(required).min(maximum);
        let replacement = AdmittedBuffer::new(admission, capacity, buffer)?;
        // Both backing allocations are charged until the old bytes are gone.
        *buffer = replacement.data;
        *self = replacement.capacity;
        Ok(())
    }
}

impl FrameCodec {
    pub(crate) fn into_tokio_framed<T>(
        mut self,
        io: T,
    ) -> Result<Framed<T, Self>, ConnectionError> {
        let Some(admission) = self.admission.as_ref() else {
            return Ok(Framed::new(io, self));
        };
        let read = AdmittedBuffer::new(admission, INITIAL_CAPACITY, &[])?;
        let write = AdmittedBuffer::new(admission, INITIAL_CAPACITY, &[])?;
        // FramedImpl drops its state buffers before the codec and its credits.
        self.wire_buffers = Some(WireBuffers {
            read: read.capacity,
            write: write.capacity,
        });
        let mut parts = FramedParts::new::<OutboundFrame>(io, self);
        parts.read_buf = read.data;
        parts.write_buf = write.data;
        let mut framed = Framed::from_parts(parts);
        // The connection sends and flushes one frame at a time.
        framed.set_backpressure_boundary(1);
        Ok(framed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::message::{
        proto::{base_command::Type, BaseCommand, CommandSend, MessageMetadata},
        Codec, Message, Payload,
    };
    use futures::{SinkExt, StreamExt};
    use std::{
        error::Error,
        sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        },
    };
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio_util::codec::{Decoder, Encoder};

    struct Credit {
        size: usize,
        used: Arc<AtomicUsize>,
    }

    impl AsRef<[u8]> for Credit {
        fn as_ref(&self) -> &[u8] {
            &[0]
        }
    }

    impl Drop for Credit {
        fn drop(&mut self) {
            self.used.fetch_sub(self.size, Ordering::SeqCst);
        }
    }

    fn admission(used: &Arc<AtomicUsize>, limit: &Arc<AtomicUsize>) -> PayloadAdmission {
        let used = Arc::clone(used);
        let limit = Arc::clone(limit);
        Arc::new(move |size| {
            used.try_update(Ordering::SeqCst, Ordering::SeqCst, |held| {
                held.checked_add(size)
                    .filter(|total| *total <= limit.load(Ordering::SeqCst))
            })
            .map_err(|_| io::ErrorKind::OutOfMemory)?;
            Ok(Bytes::from_owner(Credit {
                size,
                used: Arc::clone(&used),
            }))
        })
    }

    fn large_message() -> Message {
        Message {
            command: BaseCommand {
                r#type: Type::Send as i32,
                send: Some(CommandSend {
                    producer_id: 1,
                    sequence_id: 2,
                    ..Default::default()
                }),
                ..Default::default()
            },
            payload: Some(Payload {
                metadata: MessageMetadata {
                    producer_name: "wire-test".into(),
                    sequence_id: 2,
                    publish_time: 3,
                    ..Default::default()
                },
                data: vec![0x5a; INITIAL_CAPACITY + 1],
                data_owner: None,
            }),
        }
    }

    #[tokio::test]
    async fn partial_read_requires_growth_credit_before_framed_reserve(
    ) -> Result<(), Box<dyn Error>> {
        let used = Arc::new(AtomicUsize::new(0));
        let limit = Arc::new(AtomicUsize::new(INITIAL_CAPACITY * 2));
        let (io, mut peer) = tokio::io::duplex(INITIAL_CAPACITY * 4);
        let mut framed =
            FrameCodec::new(Some(INITIAL_CAPACITY * 2), Some(admission(&used, &limit)))?
                .into_tokio_framed(io)?;
        let mut frame = BytesMut::new();
        Codec.encode(large_message(), &mut frame)?;
        peer.write_all(&frame).await?;
        let result = framed.next().await.ok_or("missing read admission error")?;
        assert!(
            matches!(result, Err(ConnectionError::Io(error)) if error.kind() == io::ErrorKind::OutOfMemory)
        );
        assert_eq!(framed.read_buffer().as_ref(), &frame[..INITIAL_CAPACITY]);
        assert_eq!(framed.read_buffer().capacity(), INITIAL_CAPACITY);
        assert_eq!(used.load(Ordering::SeqCst), INITIAL_CAPACITY * 2);
        drop(framed);
        assert_eq!(used.load(Ordering::SeqCst), 0);
        Ok(())
    }

    #[tokio::test]
    async fn write_growth_requires_overlap_credit_and_preserves_wire() -> Result<(), Box<dyn Error>>
    {
        let used = Arc::new(AtomicUsize::new(0));
        // The final buffers would fit, but the old and new write allocations overlap.
        let limit = Arc::new(AtomicUsize::new(INITIAL_CAPACITY * 3));
        let (io, mut peer) = tokio::io::duplex(INITIAL_CAPACITY * 4);
        let mut framed =
            FrameCodec::new(Some(INITIAL_CAPACITY * 2), Some(admission(&used, &limit)))?
                .into_tokio_framed(io)?;
        let result = framed.send(large_message().into()).await;
        assert!(
            matches!(result, Err(ConnectionError::Io(error)) if error.kind() == io::ErrorKind::OutOfMemory)
        );
        assert!(framed.write_buffer().is_empty());
        assert_eq!(framed.write_buffer().capacity(), INITIAL_CAPACITY);
        assert_eq!(used.load(Ordering::SeqCst), INITIAL_CAPACITY * 2);

        limit.store(INITIAL_CAPACITY * 4, Ordering::SeqCst);
        framed.send(large_message().into()).await?;
        let mut expected = BytesMut::new();
        Codec.encode(large_message(), &mut expected)?;
        let mut observed = BytesMut::zeroed(expected.len());
        peer.read_exact(&mut observed).await?;
        assert_eq!(observed, expected);
        let decoded = Codec
            .decode(&mut observed)?
            .ok_or("missing written frame")?;
        assert_eq!(
            decoded.payload.ok_or("missing written payload")?.data,
            large_message().payload.ok_or("missing input payload")?.data
        );
        assert_eq!(used.load(Ordering::SeqCst), INITIAL_CAPACITY * 3);
        drop(framed);
        assert_eq!(used.load(Ordering::SeqCst), 0);
        Ok(())
    }
}
