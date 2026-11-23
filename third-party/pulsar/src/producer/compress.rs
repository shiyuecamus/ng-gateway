//! Admission and ownership of producer compression output.
use super::ProducerMessage;
use crate::{
    compression::Compression,
    error::{ConnectionError, ProducerError},
    executor::PayloadAdmission,
    proto::CompressionType,
    Error,
};
use bytes::Bytes;
use std::io;
#[cfg(any(feature = "flate2", feature = "zstd"))]
use std::io::Read;

mod workspace;

/// The actual output storage retires before the credit that admitted it.
struct CompressedBody {
    data: Vec<u8>,
    credit: Option<Bytes>,
}

impl CompressedBody {
    fn new(capacity: usize, admission: Option<&PayloadAdmission>) -> Result<Self, ProducerError> {
        let credit = admission
            .map(|admit| admit(capacity))
            .transpose()
            .map_err(ProducerError::Io)?;
        let mut data = Vec::new();
        data.try_reserve_exact(capacity)
            .map_err(|_| ProducerError::Io(io::ErrorKind::OutOfMemory.into()))?;
        if data.capacity() != capacity {
            return Err(ProducerError::Io(io::ErrorKind::OutOfMemory.into()));
        }
        data.resize(capacity, 0);
        Ok(Self { data, credit })
    }

    #[cfg(any(feature = "flate2", feature = "zstd"))]
    fn read<R: Read>(
        open: impl FnOnce() -> io::Result<R>,
        maximum: usize,
        admission: Option<&PayloadAdmission>,
    ) -> Result<Self, ProducerError> {
        let mut body = Self::new(256.min(maximum), admission)?;
        let mut reader = open().map_err(ProducerError::Io)?;
        let mut written = 0;
        loop {
            if written == body.data.len() {
                // Probe EOF without reserving a second backing for an exact fit.
                let mut next = [0];
                if reader.read(&mut next).map_err(ProducerError::Io)? == 0 {
                    break;
                }
                if written == maximum {
                    return Err(oversized_body());
                }
                let capacity = written.saturating_mul(2).max(1).min(maximum);
                let mut replacement = Self::new(capacity, admission)?;
                replacement.data[..written].copy_from_slice(&body.data);
                replacement.data[written] = next[0];
                // The old allocation and credit are still live during replacement.
                body = replacement;
                written += 1;
            } else {
                let count = reader
                    .read(&mut body.data[written..])
                    .map_err(ProducerError::Io)?;
                if count == 0 {
                    break;
                }
                written += count;
            }
        }
        body.data.truncate(written);
        Ok(body)
    }
}

fn oversized_body() -> ProducerError {
    ProducerError::Connection(ConnectionError::Encoding(
        "Pulsar compressed body exceeds maximum frame bytes".into(),
    ))
}

impl ProducerMessage {
    pub(super) fn compress(
        mut self,
        compression: Option<&Compression>,
        maximum_frame: Option<usize>,
        admission: Option<&PayloadAdmission>,
    ) -> Result<Self, Error> {
        if matches!(compression, None | Some(Compression::None)) {
            return Ok(self);
        }
        let input_size = u32::try_from(self.payload.len())
            .map_err(|_| ProducerError::Io(io::ErrorKind::InvalidInput.into()))?;
        let maximum = maximum_frame.unwrap_or(u32::MAX as usize);
        let input = self.payload.as_slice();
        let (kind, body) = match compression {
            None | Some(Compression::None) => return Ok(self),
            #[cfg(feature = "lz4")]
            Some(Compression::Lz4(compression)) => {
                let capacity =
                    lz4::block::compress_bound(input.len()).map_err(ProducerError::Io)?;
                let _workspace =
                    workspace::admit(admission, || Ok(workspace::lz4_capacity(compression.mode)))?;
                let mut body = CompressedBody::new(capacity, admission)?;
                let written = lz4::block::compress_to_buffer(
                    input,
                    Some(compression.mode),
                    false,
                    &mut body.data,
                )
                .map_err(ProducerError::Io)?;
                body.data.truncate(written);
                (CompressionType::Lz4, body)
            }
            #[cfg(feature = "flate2")]
            Some(Compression::Zlib(compression)) => {
                let _workspace = workspace::admit(admission, || Ok(workspace::ZLIB_CAPACITY))?;
                let body = CompressedBody::read(
                    || Ok(flate2::bufread::ZlibEncoder::new(input, compression.level)),
                    maximum,
                    admission,
                )?;
                (CompressionType::Zlib, body)
            }
            #[cfg(feature = "zstd")]
            Some(Compression::Zstd(compression)) => {
                let _workspace =
                    workspace::admit(admission, || workspace::zstd_capacity(compression.level))?;
                let body = CompressedBody::read(
                    || zstd::stream::read::Encoder::with_buffer(input, compression.level),
                    maximum,
                    admission,
                )?;
                (CompressionType::Zstd, body)
            }
            #[cfg(feature = "snap")]
            Some(Compression::Snappy(..)) => {
                let capacity = snap::raw::max_compress_len(input.len());
                if capacity == 0 {
                    return Err(ProducerError::Io(io::ErrorKind::InvalidInput.into()).into());
                }
                let _workspace =
                    workspace::admit(admission, || Ok(workspace::snappy_capacity(input.len())))?;
                let mut body = CompressedBody::new(capacity, admission)?;
                let written = snap::raw::Encoder::new()
                    .compress(input, &mut body.data)
                    .map_err(|error| {
                        ProducerError::Io(io::Error::new(io::ErrorKind::InvalidData, error))
                    })?;
                body.data.truncate(written);
                (CompressionType::Snappy, body)
            }
        };
        if body.data.len() > maximum {
            return Err(oversized_body().into());
        }
        // Transfer only after successful compression. The old source data drops
        // while its credit is still alive.
        self.payload = body.data;
        if admission.is_some() {
            self.data_owner = body.credit;
        }
        self.uncompressed_size = Some(input_size);
        self.compression = Some(kind.into());
        Ok(self)
    }
}

#[cfg(all(
    test,
    feature = "lz4",
    feature = "flate2",
    feature = "zstd",
    feature = "snap"
))]
mod tests {
    use super::*;
    use crate::{ConsumerMessageLimits, Payload};
    use rand::{rngs::StdRng, RngCore, SeedableRng};
    use std::{
        error::Error as StdError,
        sync::{
            atomic::{AtomicBool, AtomicUsize, Ordering},
            Arc,
        },
    };

    struct WorkspaceRetired(Arc<AtomicBool>);

    impl AsRef<[u8]> for WorkspaceRetired {
        fn as_ref(&self) -> &[u8] {
            &[0]
        }
    }

    impl Drop for WorkspaceRetired {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    #[test]
    fn every_codec_admits_output_and_roundtrips_at_the_native_receiver(
    ) -> Result<(), Box<dyn StdError>> {
        let mut fixture = [0; 4096];
        StdRng::seed_from_u64(207).fill_bytes(&mut fixture);
        let compressions = [
            Compression::Lz4(Default::default()),
            Compression::Zlib(Default::default()),
            Compression::Zstd(Default::default()),
            Compression::Snappy(Default::default()),
        ];
        for plain in [b"".as_slice(), fixture.as_slice()] {
            for compression in &compressions {
                let requested = Arc::new(AtomicUsize::new(0));
                let observed = Arc::clone(&requested);
                let retired = Arc::new(AtomicBool::new(false));
                let workspace_retired = Arc::clone(&retired);
                let admission: PayloadAdmission = Arc::new(move |size| {
                    let previous = observed.swap(size, Ordering::SeqCst);
                    if previous == 0 {
                        Ok(Bytes::from_owner(WorkspaceRetired(Arc::clone(
                            &workspace_retired,
                        ))))
                    } else {
                        assert!(!workspace_retired.load(Ordering::SeqCst));
                        Ok(Bytes::from_static(b"output"))
                    }
                });
                let compressed = ProducerMessage {
                    payload: plain.to_vec(),
                    data_owner: Some(Bytes::from_static(b"input")),
                    ..Default::default()
                }
                .compress(Some(compression), Some(65536), Some(&admission))?;
                assert!(retired.load(Ordering::SeqCst));
                assert_eq!(compressed.uncompressed_size, Some(plain.len() as u32));
                assert_eq!(compressed.data_owner.as_deref(), Some(b"output".as_slice()));
                assert_eq!(
                    compressed.payload.capacity(),
                    requested.load(Ordering::SeqCst)
                );
                let payload = Payload {
                    metadata: crate::message::Metadata {
                        compression: compressed.compression,
                        uncompressed_size: compressed.uncompressed_size,
                        ..Default::default()
                    },
                    data: compressed.payload,
                    data_owner: compressed.data_owner,
                };
                let limits = ConsumerMessageLimits::new(plain.len().max(1), 1, 8 * 1024 * 1024)?;
                assert_eq!(payload.decompress(Some(limits), None)?.data, plain);
            }
        }
        Ok(())
    }

    #[test]
    fn streaming_refusal_requires_old_and_new_output_credit_at_the_same_time(
    ) -> Result<(), Box<dyn StdError>> {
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

        let used = Arc::new(AtomicUsize::new(0));
        let observed = Arc::clone(&used);
        let admission: PayloadAdmission = Arc::new(move |size| {
            observed
                .try_update(Ordering::SeqCst, Ordering::SeqCst, |held| {
                    held.checked_add(size).filter(|total| *total <= 512)
                })
                .map_err(|_| io::ErrorKind::OutOfMemory)?;
            Ok(Bytes::from_owner(Credit {
                size,
                used: Arc::clone(&observed),
            }))
        });
        let result = CompressedBody::read(|| Ok(&[b'x'; 300][..]), 512, Some(&admission));
        assert!(
            matches!(result, Err(ProducerError::Io(error)) if error.kind() == io::ErrorKind::OutOfMemory)
        );
        assert_eq!(used.load(Ordering::SeqCst), 0);
        let oversized = CompressedBody::read(|| Ok(&[b'x'; 257][..]), 256, Some(&admission));
        assert!(matches!(
            oversized,
            Err(ProducerError::Connection(ConnectionError::Encoding(_)))
        ));
        assert_eq!(used.load(Ordering::SeqCst), 0);

        let body = CompressedBody::read(|| Ok(&[b'x'; 256][..]), 256, Some(&admission))?;
        assert_eq!(body.data.len(), 256);
        assert_eq!(used.load(Ordering::SeqCst), 256);
        drop(body);
        assert_eq!(used.load(Ordering::SeqCst), 0);
        Ok(())
    }
    #[test]
    fn producer_workspace_refusal_precedes_output_allocation() -> Result<(), Box<dyn StdError>> {
        let calls = Arc::new(AtomicUsize::new(0));
        let observed = Arc::clone(&calls);
        let admission: PayloadAdmission = Arc::new(move |capacity| {
            observed.fetch_add(1, Ordering::SeqCst);
            if capacity <= 256 {
                Ok(Bytes::from_static(b"output"))
            } else {
                Err(io::ErrorKind::OutOfMemory.into())
            }
        });
        let result = ProducerMessage {
            payload: b"state".repeat(64),
            ..Default::default()
        }
        .compress(
            Some(&Compression::Zlib(Default::default())),
            Some(65536),
            Some(&admission),
        );
        assert!(
            matches!(result, Err(Error::Producer(ProducerError::Io(error))) if error.kind() == io::ErrorKind::OutOfMemory),
            "producer workspace must be admitted before the output allocation"
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        Ok(())
    }
}
