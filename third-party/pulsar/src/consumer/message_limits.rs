//! Caller-owned numeric bounds around the existing native compression libraries.
use crate::{
    error::ConsumerError, executor::PayloadAdmission, message::Metadata, proto::CompressionType,
    Error, Payload,
};
use std::io;
#[cfg(any(feature = "flate2", feature = "zstd"))]
use std::io::Read;
#[cfg(feature = "zstd")]
use zstd::zstd_safe;

/// Hard limits for one decoded payload, its batch count and the decompressor window.
#[derive(Clone, Copy, Debug)]
pub struct ConsumerMessageLimits {
    max_payload_bytes: usize,
    max_batch_messages: usize,
    #[cfg(feature = "zstd")]
    max_window_log: u32,
}
impl ConsumerMessageLimits {
    /// Validate protocol-sized bounds; the application supplies every numeric policy.
    /// Zstd's window is limited to the largest power of two within `max_window_bytes`.
    pub fn new(
        max_payload_bytes: usize,
        max_batch_messages: usize,
        max_window_bytes: usize,
    ) -> io::Result<Self> {
        if max_payload_bytes == 0
            || max_payload_bytes > u32::MAX as usize
            || max_batch_messages == 0
            || max_batch_messages > i32::MAX as usize
            || !(1024..=u32::MAX as usize).contains(&max_window_bytes)
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid consumer message limits",
            ));
        }
        Ok(Self {
            max_payload_bytes,
            max_batch_messages,
            #[cfg(feature = "zstd")]
            max_window_log: usize::BITS - 1 - max_window_bytes.leading_zeros(),
        })
    }
    pub(crate) fn message_count(&self, metadata: &Metadata) -> io::Result<usize> {
        let count = match metadata.num_messages_in_batch {
            None => 1,
            Some(count) if count > 0 => count as usize,
            Some(_) => return Err(invalid("invalid declared batch count")),
        };
        if count > self.max_batch_messages {
            return Err(invalid("batch count exceeds configured limit"));
        }
        Ok(count)
    }
}
fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}
fn consumer_error(error: io::Error) -> Error {
    ConsumerError::Io(error).into()
}
#[cfg(any(
    feature = "lz4",
    feature = "snap",
    feature = "flate2",
    feature = "zstd"
))]
fn receiving_buffer(length: usize) -> io::Result<Vec<u8>> {
    let mut output = Vec::new();
    output
        .try_reserve_exact(length)
        .map_err(|_| io::ErrorKind::OutOfMemory)?;
    if output.capacity() != length {
        return Err(io::ErrorKind::OutOfMemory.into());
    }
    output.resize(length, 0);
    Ok(output)
}
#[cfg(any(feature = "flate2", feature = "zstd"))]
fn read_output(decoder: &mut impl Read, limit: Option<usize>) -> io::Result<Vec<u8>> {
    let Some(limit) = limit else {
        let mut output = Vec::new();
        decoder.read_to_end(&mut output)?;
        return Ok(output);
    };
    let mut output = receiving_buffer(limit)?;
    let mut written = 0;
    while written < limit {
        let count = decoder.read(&mut output[written..])?;
        if count == 0 {
            output.truncate(written);
            return Ok(output);
        }
        written += count;
    }
    let mut extra = [0];
    if decoder.read(&mut extra)? != 0 {
        return Err(invalid(
            "decoded payload exceeds configured or declared size",
        ));
    }
    Ok(output)
}

#[cfg(feature = "flate2")]
const ZLIB_WINDOW_CAPACITY: usize = 32 * 1024 + 64;

#[cfg(feature = "zstd")]
fn zstd_workspace(mut source: &[u8], max_window_log: u32) -> io::Result<usize> {
    let ceiling = 1u64 << max_window_log;
    // A skippable frame can use the decoder's four-byte minimum input buffer.
    let mut capacity = 4usize;
    while !source.is_empty() {
        let magic = source
            .first_chunk::<4>()
            .copied()
            .map(u32::from_le_bytes)
            .ok_or_else(|| invalid("truncated Zstd frame magic"))?;
        if magic == zstd_safe::MAGICNUMBER {
            let content_size = zstd_safe::get_frame_content_size(source)
                .map_err(|_| invalid("invalid Zstd frame header"))?;
            let descriptor = *source
                .get(4)
                .ok_or_else(|| invalid("truncated Zstd frame descriptor"))?;
            let window = if descriptor & 0x20 != 0 {
                // RFC 8878 single-segment frames use the content size as the window.
                content_size.ok_or_else(|| invalid("missing single-segment Zstd content size"))?
            } else {
                let descriptor = *source
                    .get(5)
                    .ok_or_else(|| invalid("truncated Zstd window descriptor"))?;
                let base = 1u64 << (10 + u32::from(descriptor >> 3));
                base + (base / 8) * u64::from(descriptor & 7)
            };
            if window > ceiling {
                return Err(invalid("declared Zstd window exceeds configured limit"));
            }
            // zstd 1.5.7 clamps the streaming window to 1 KiB. Its data
            // buffers cover that window, three blocks and 64 bytes of padding.
            let window = window.max(1024) as usize;
            let block = window.min(zstd_safe::BLOCKSIZE_MAX as usize);
            capacity = capacity.max(window + 3 * block + 64);
        } else if magic & zstd_safe::MAGIC_SKIPPABLE_MASK != zstd_safe::MAGIC_SKIPPABLE_START {
            // The legacy decoder does not enforce the modern streaming window limit.
            return Err(invalid("unsupported Zstd frame magic"));
        }
        let length = zstd_safe::find_frame_compressed_size(source)
            .map_err(|_| invalid("invalid Zstd frame extent"))?;
        source = &source[length..];
    }
    Ok(capacity)
}

impl Payload {
    /// Refuse declared expansion before decoding, then enforce the actual output as it is received.
    pub(crate) fn decompress(
        mut self,
        limits: Option<ConsumerMessageLimits>,
        admission: Option<&PayloadAdmission>,
    ) -> Result<Self, Error> {
        let compression = self
            .metadata
            .compression
            .map(CompressionType::try_from)
            .transpose()
            .map_err(|error| {
                consumer_error(io::Error::other(format!(
                    "unknown compression type: {error}"
                )))
            })?
            .unwrap_or(CompressionType::None);
        let missing = match compression {
            CompressionType::Lz4 if !cfg!(feature = "lz4") => Some(("LZ4", "lz4")),
            CompressionType::Zlib if !cfg!(feature = "flate2") => Some(("zlib", "flate2")),
            CompressionType::Zstd if !cfg!(feature = "zstd") => Some(("zstd", "zstd")),
            CompressionType::Snappy if !cfg!(feature = "snap") => Some(("Snappy", "snap")),
            _ => None,
        };
        if let Some((name, feature)) = missing {
            return Err(consumer_error(io::Error::other(format!(
                "got a {name} compressed message but '{feature}' cargo feature is deactivated"
            ))));
        }
        if let Some(limits) = limits {
            limits
                .message_count(&self.metadata)
                .map_err(consumer_error)?;
        }
        if compression == CompressionType::None {
            if limits.is_some_and(|limits| self.data.len() > limits.max_payload_bytes) {
                return Err(consumer_error(invalid(
                    "decoded payload exceeds configured limit",
                )));
            }
            return Ok(self);
        }
        let declared = self.metadata.uncompressed_size.map(|size| size as usize);
        let output_limit = if limits.is_some() || admission.is_some() {
            let size = declared.ok_or_else(|| {
                consumer_error(invalid("compressed payload has no declared decoded size"))
            })?;
            if limits.is_some_and(|limits| size > limits.max_payload_bytes) {
                return Err(consumer_error(invalid(
                    "declared decoded payload exceeds configured limit",
                )));
            }
            Some(size)
        } else {
            None
        };
        let reserve_output = || {
            admission
                .zip(output_limit)
                .map(|(admit, capacity)| admit(capacity))
                .transpose()
                .map_err(consumer_error)
        };
        let (output, owner) = match compression {
            #[cfg(feature = "lz4")]
            CompressionType::Lz4 => {
                let size = self
                    .metadata
                    .uncompressed_size
                    .map(i32::try_from)
                    .transpose()
                    .map_err(|_| {
                        consumer_error(invalid("LZ4 decoded size exceeds its length field"))
                    })?;
                let owner = reserve_output()?;
                let output = if let Some(length) = output_limit {
                    let mut output = receiving_buffer(length).map_err(consumer_error)?;
                    let written = lz4::block::decompress_to_buffer(&self.data, size, &mut output)
                        .map_err(consumer_error)?;
                    output.truncate(written);
                    output
                } else {
                    lz4::block::decompress(&self.data, size).map_err(consumer_error)?
                };
                (output, owner)
            }
            #[cfg(feature = "flate2")]
            CompressionType::Zlib => {
                let owner = reserve_output()?;
                // DEFLATE history plus the selected zlib-rs backend's data padding.
                let _workspace = admission
                    .map(|admit| admit(ZLIB_WINDOW_CAPACITY))
                    .transpose()
                    .map_err(consumer_error)?;
                let mut decoder = flate2::bufread::ZlibDecoder::new(self.data.as_slice());
                (
                    read_output(&mut decoder, output_limit).map_err(consumer_error)?,
                    owner,
                )
            }
            #[cfg(feature = "zstd")]
            CompressionType::Zstd => {
                // zstd 1.5.7 defaults to a 128 MiB streaming window.
                let window_log = limits
                    .map(|limits| limits.max_window_log)
                    .or_else(|| admission.map(|_| 27));
                if let Some(window_log) = window_log {
                    // The library can choose a single-pass decoder before checking
                    // its streaming limit. Check every RFC frame before decoding.
                    let capacity =
                        zstd_workspace(&self.data, window_log).map_err(consumer_error)?;
                    let owner = reserve_output()?;
                    let _workspace = admission
                        .map(|admit| admit(capacity))
                        .transpose()
                        .map_err(consumer_error)?;
                    let mut decoder =
                        zstd::stream::read::Decoder::with_buffer(self.data.as_slice())
                            .map_err(consumer_error)?;
                    decoder.window_log_max(window_log).map_err(consumer_error)?;
                    (
                        read_output(&mut decoder, output_limit).map_err(consumer_error)?,
                        owner,
                    )
                } else {
                    let mut decoder = zstd::stream::read::Decoder::new(self.data.as_slice())
                        .map_err(consumer_error)?;
                    (
                        read_output(&mut decoder, None).map_err(consumer_error)?,
                        None,
                    )
                }
            }
            #[cfg(feature = "snap")]
            CompressionType::Snappy => {
                let length = snap::raw::decompress_len(&self.data).map_err(|error| {
                    consumer_error(io::Error::new(io::ErrorKind::InvalidData, error))
                })?;
                if limits.is_some_and(|limits| length > limits.max_payload_bytes)
                    || output_limit.is_some_and(|declared| length != declared)
                {
                    return Err(consumer_error(invalid(
                        "Snappy decoded length exceeds limit or differs from declaration",
                    )));
                }
                let owner = reserve_output()?;
                let mut output = receiving_buffer(length).map_err(consumer_error)?;
                let written = snap::raw::Decoder::new()
                    .decompress(&self.data, &mut output)
                    .map_err(|error| {
                        consumer_error(io::Error::new(io::ErrorKind::InvalidData, error))
                    })?;
                output.truncate(written);
                (output, owner)
            }
            _ => return Err(consumer_error(invalid("unsupported compressed payload"))),
        };
        if output_limit.is_some_and(|size| output.len() != size) {
            drop(output);
            return Err(consumer_error(invalid(
                "decoded payload size differs from declaration",
            )));
        }
        self.data = output;
        if let Some(owner) = owner {
            self.data_owner = Some(owner);
        }
        Ok(self)
    }
}

#[cfg(all(test, feature = "flate2"))]
mod tests {
    use super::*;
    use std::{error::Error as StdError, io::Write};
    fn compressed_fixture() -> Result<Payload, Box<dyn StdError>> {
        let source = [b'x'; 16384];
        let mut encoder =
            flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(&source)?;
        Ok(Payload {
            metadata: Metadata {
                compression: Some(CompressionType::Zlib as i32),
                uncompressed_size: Some(source.len() as u32),
                ..Default::default()
            },
            data: encoder.finish()?,
            data_owner: None,
        })
    }
    #[test]
    fn declared_expansion_is_rejected_before_decoder_allocation() -> Result<(), Box<dyn StdError>> {
        let result = compressed_fixture()?.decompress(
            Some(ConsumerMessageLimits::new(1024, 8, 8 * 1024 * 1024)?),
            None,
        );
        assert!(
            matches!(result, Err(Error::Consumer(ConsumerError::Io(ref error))) if error.kind()==io::ErrorKind::InvalidData),
            "declared decoded output must be refused before decoder allocation"
        );
        Ok(())
    }
    #[test]
    fn excessive_batch_declaration_is_refused_before_parser_expansion(
    ) -> Result<(), Box<dyn StdError>> {
        let payload = Payload {
            metadata: Metadata {
                num_messages_in_batch: Some(i32::MAX),
                ..Default::default()
            },
            data: Vec::new(),
            data_owner: None,
        };
        let result = payload.decompress(
            Some(ConsumerMessageLimits::new(1024, 8, 8 * 1024 * 1024)?),
            None,
        );
        assert!(
            matches!(result, Err(Error::Consumer(ConsumerError::Io(ref error))) if error.kind()==io::ErrorKind::InvalidData),
            "batch count must be refused before native parser collection"
        );
        Ok(())
    }

    /// Pulsar uses a raw Snappy block; its framing is already supplied by the wire protocol.
    #[cfg(feature = "snap")]
    #[test]
    fn official_raw_snappy_literal_is_decoded() -> Result<(), Box<dyn StdError>> {
        let payload = Payload {
            metadata: Metadata {
                compression: Some(CompressionType::Snappy as i32),
                uncompressed_size: Some(5),
                ..Default::default()
            },
            data: b"\x05\x10state".to_vec(),
            data_owner: None,
        };
        assert_eq!(payload.decompress(None, None)?.data, b"state");
        Ok(())
    }

    #[cfg(all(feature = "lz4", feature = "zstd", feature = "snap"))]
    fn encoded(kind: CompressionType, source: &[u8]) -> Result<Payload, Box<dyn StdError>> {
        let data = match kind {
            CompressionType::None => source.to_vec(),
            CompressionType::Lz4 => lz4::block::compress(source, None, false)?,
            CompressionType::Zlib => {
                let mut encoder =
                    flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
                encoder.write_all(source)?;
                encoder.finish()?
            }
            CompressionType::Zstd => zstd::stream::encode_all(source, 1)?,
            CompressionType::Snappy => snap::raw::Encoder::new().compress_vec(source)?,
        };
        Ok(Payload {
            metadata: Metadata {
                compression: Some(kind as i32),
                uncompressed_size: Some(u32::try_from(source.len())?),
                ..Default::default()
            },
            data,
            data_owner: None,
        })
    }

    #[cfg(all(feature = "lz4", feature = "zstd", feature = "snap"))]
    #[test]
    fn every_codec_preserves_inclusive_output_and_rejects_false_declarations(
    ) -> Result<(), Box<dyn StdError>> {
        for kind in [
            CompressionType::Lz4,
            CompressionType::Zlib,
            CompressionType::Zstd,
            CompressionType::Snappy,
        ] {
            for source in [b"".as_slice(), b"state".as_slice(), &[b'x'; 4096]] {
                let limits = ConsumerMessageLimits::new(source.len().max(1), 8, 8 * 1024 * 1024)?;
                assert_eq!(
                    encoded(kind, source)?.decompress(Some(limits), None)?.data,
                    source,
                    "{kind:?}"
                );
                let mut lie = encoded(kind, source)?;
                lie.metadata.uncompressed_size = Some(u32::try_from(source.len() + 1)?);
                let limits = ConsumerMessageLimits::new(source.len() + 1, 8, 8 * 1024 * 1024)?;
                assert!(
                    matches!(
                        lie.decompress(Some(limits), None),
                        Err(Error::Consumer(ConsumerError::Io(_)))
                    ),
                    "{kind:?}"
                );
            }
        }
        Ok(())
    }

    #[cfg(all(feature = "lz4", feature = "zstd", feature = "snap"))]
    #[test]
    fn lying_small_or_missing_declarations_never_bypass_actual_output_limit(
    ) -> Result<(), Box<dyn StdError>> {
        let limits = ConsumerMessageLimits::new(1024, 8, 8 * 1024 * 1024)?;
        for kind in [
            CompressionType::Lz4,
            CompressionType::Zlib,
            CompressionType::Zstd,
            CompressionType::Snappy,
        ] {
            let mut payload = encoded(kind, &[b'x'; 16384])?;
            payload.metadata.uncompressed_size = Some(1);
            assert!(
                matches!(
                    payload.decompress(Some(limits), None),
                    Err(Error::Consumer(ConsumerError::Io(_)))
                ),
                "{kind:?}"
            );
            let mut payload = encoded(kind, b"state")?;
            payload.metadata.uncompressed_size = None;
            assert!(
                matches!(payload.decompress(Some(limits), None), Err(Error::Consumer(ConsumerError::Io(ref error))) if error.kind()==io::ErrorKind::InvalidData),
                "{kind:?}"
            );
        }
        Ok(())
    }

    #[test]
    fn plain_payload_and_nonpositive_batch_counts_are_bounded() -> Result<(), Box<dyn StdError>> {
        let limits = ConsumerMessageLimits::new(5, 2, 1024)?;
        for count in [0, -1, 3, i32::MAX] {
            let payload = Payload {
                metadata: Metadata {
                    num_messages_in_batch: Some(count),
                    ..Default::default()
                },
                data: b"state".to_vec(),
                data_owner: None,
            };
            assert!(
                matches!(payload.decompress(Some(limits), None), Err(Error::Consumer(ConsumerError::Io(ref error))) if error.kind()==io::ErrorKind::InvalidData)
            );
        }
        let plain = Payload {
            metadata: Metadata::default(),
            data: b"state".to_vec(),
            data_owner: None,
        };
        assert_eq!(plain.decompress(Some(limits), None)?.data, b"state");
        let plain = Payload {
            metadata: Metadata::default(),
            data: b"larger".to_vec(),
            data_owner: None,
        };
        assert!(
            matches!(plain.decompress(Some(limits), None), Err(Error::Consumer(ConsumerError::Io(ref error))) if error.kind()==io::ErrorKind::InvalidData)
        );
        Ok(())
    }

    #[test]
    fn exact_batch_boundary_keeps_original_member_metadata() -> Result<(), Box<dyn StdError>> {
        let mut data = Vec::new();
        for value in *b"ab" {
            crate::message::BatchedMessage {
                metadata: crate::message::proto::SingleMessageMetadata {
                    payload_size: 1,
                    ..Default::default()
                },
                payload: vec![value],
            }
            .serialize(&mut data);
        }
        let payload = Payload {
            metadata: Metadata {
                num_messages_in_batch: Some(2),
                ..Default::default()
            },
            data,
            data_owner: None,
        };
        let payload = payload.decompress(Some(ConsumerMessageLimits::new(1024, 2, 1024)?), None)?;
        let expanded: Vec<_> =
            crate::consumer::batched_message_iterator::BatchedMessageIterator::new(
                crate::message::proto::MessageIdData {
                    ledger_id: 1,
                    entry_id: 2,
                    ..Default::default()
                },
                payload.into(),
                None,
            )?
            .collect();
        assert_eq!(expanded.len(), 2);
        assert_eq!(expanded[0].1.data, b"a");
        assert_eq!(expanded[1].1.data, b"b");
        assert_eq!(expanded[1].0.batch_index, Some(1));
        Ok(())
    }

    #[cfg(feature = "zstd")]
    #[test]
    fn zstd_known_size_cannot_bypass_the_window_ceiling() -> Result<(), Box<dyn StdError>> {
        let source = [b'x'; 4096];
        let payload = Payload {
            metadata: Metadata {
                compression: Some(CompressionType::Zstd as i32),
                uncompressed_size: Some(source.len() as u32),
                ..Default::default()
            },
            // Bulk encoding emits a known content size and a single-segment frame.
            data: zstd::bulk::compress(&source, 1)?,
            data_owner: None,
        };
        assert_eq!(payload.data.get(4).map(|byte| byte & 0x20), Some(0x20));
        let limits = ConsumerMessageLimits::new(source.len(), 8, 1024)?;
        assert!(
            matches!(payload.clone().decompress(Some(limits), None), Err(Error::Consumer(ConsumerError::Io(error))) if error.kind() == io::ErrorKind::InvalidData),
            "single-pass native decode must still enforce the window ceiling"
        );
        let limits = ConsumerMessageLimits::new(source.len(), 8, source.len())?;
        assert_eq!(payload.decompress(Some(limits), None)?.data, source);
        Ok(())
    }

    #[cfg(feature = "zstd")]
    #[test]
    fn concatenated_zstd_checks_every_window_and_skips_metadata() -> Result<(), Box<dyn StdError>> {
        let first = b"first";
        let second = [b'x'; 4096];
        let mut data = zstd::bulk::compress(first, 1)?;
        data.extend_from_slice(&[0x5a, 0x2a, 0x4d, 0x18, 3, 0, 0, 0, b'a', b'b', b'c']);
        data.extend_from_slice(&zstd::bulk::compress(&second, 1)?);
        let len = first.len() + second.len();
        let payload = Payload {
            metadata: Metadata {
                compression: Some(CompressionType::Zstd as i32),
                uncompressed_size: Some(len as u32),
                ..Default::default()
            },
            data,
            data_owner: None,
        };
        let small = ConsumerMessageLimits::new(len, 8, 1024)?;
        assert!(
            matches!(payload.clone().decompress(Some(small), None), Err(Error::Consumer(ConsumerError::Io(error))) if error.kind() == io::ErrorKind::InvalidData)
        );
        let limits = ConsumerMessageLimits::new(len, 8, second.len())?;
        let mut legacy_suffix = payload.clone();
        legacy_suffix
            .data
            .extend_from_slice(&0xfd2fb527u32.to_le_bytes());
        assert!(
            matches!(legacy_suffix.decompress(Some(limits), None), Err(Error::Consumer(ConsumerError::Io(error))) if error.to_string() == "unsupported Zstd frame magic")
        );

        let requests = std::sync::Arc::new(parking_lot::Mutex::new(Vec::new()));
        let observed = std::sync::Arc::clone(&requests);
        let admission: PayloadAdmission = std::sync::Arc::new(move |capacity| {
            let mut requests = observed.lock();
            requests.push(capacity);
            if requests.len() == 1 {
                Ok(bytes::Bytes::from_static(b"output owner"))
            } else {
                Err(io::ErrorKind::OutOfMemory.into())
            }
        });
        let ample_window = ConsumerMessageLimits::new(len, 8, 8 * 1024 * 1024)?;
        assert!(
            matches!(payload.clone().decompress(Some(ample_window), Some(&admission)), Err(Error::Consumer(ConsumerError::Io(error))) if error.kind() == io::ErrorKind::OutOfMemory)
        );
        assert_eq!(requests.lock().as_slice(), &[len, 4 * second.len() + 64]);

        let output = payload.decompress(Some(limits), None)?;
        assert_eq!(&output.data[..first.len()], first);
        assert_eq!(&output.data[first.len()..], second);
        Ok(())
    }

    #[cfg(feature = "zstd")]
    #[test]
    fn zstd_window_policy_is_independent_from_logical_output() -> Result<(), Box<dyn StdError>> {
        let source = [b'x'; 65536];
        let mut encoder = zstd::stream::write::Encoder::new(Vec::new(), 1)?;
        encoder.window_log(20)?;
        encoder.write_all(&source)?;
        let data = encoder.finish()?;
        let payload = Payload {
            metadata: Metadata {
                compression: Some(CompressionType::Zstd as i32),
                uncompressed_size: Some(source.len() as u32),
                ..Default::default()
            },
            data,
            data_owner: None,
        };
        assert!(matches!(
            payload.clone().decompress(
                Some(ConsumerMessageLimits::new(source.len(), 8, 1024)?),
                None
            ),
            Err(Error::Consumer(ConsumerError::Io(_)))
        ));
        assert_eq!(
            payload
                .decompress(
                    Some(ConsumerMessageLimits::new(
                        source.len(),
                        8,
                        8 * 1024 * 1024
                    )?),
                    None
                )?
                .data,
            source
        );
        Ok(())
    }
}
