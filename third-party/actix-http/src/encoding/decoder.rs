//! Stream decoders with original-source storage and supervised native work.

use crate::header::HeaderMap;
use crate::{
    encoding::Writer,
    error::PayloadError,
    header::{ContentEncoding, CONTENT_ENCODING},
};
use bytes::Bytes;
#[cfg(feature = "compress-gzip")]
use flate2::write::{GzDecoder, ZlibDecoder};
use futures_core::{ready, Stream};
use ng_gateway_runtime::{
    admission::{
        blocking::{BlockingResult, BlockingWork},
        future::AdmittedFuture,
        output::Output,
        ByteLease,
    },
    allocation::Buffer,
};
use std::{
    future::Future,
    io::{self, Write as _},
    pin::Pin,
    task::{Context, Poll},
};
use tokio::task::{spawn_blocking, JoinHandle};
#[cfg(feature = "compress-zstd")]
use zstd::stream::write::Decoder as ZstdDecoder;

const MAX_CHUNK_SIZE_DECODE_IN_PLACE: usize = 2049;

pin_project_lite::pin_project! {
    /// A decoded stream retains its producing origin through native callback retirement.
    pub struct Decoder<S> {
        decoder: Option<ContentDecoder>,
        #[pin]
        stream: S,
        eof: bool,
        error: Option<io::Error>,
        fut: Option<DecodingWork>,
        owner: Option<Output>,
    }
}

impl<S> Decoder<S>
where
    S: Stream<Item = Result<Bytes, PayloadError>>,
{
    /// Construct the ordinary upstream stream decoder.
    pub fn new(stream: S, encoding: ContentEncoding) -> Self {
        let (decoder, error) = match ContentDecoder::select(encoding, None, None) {
            Ok(decoder) => (decoder, None),
            Err(error) => (None, Some(error)),
        };
        Self {
            decoder,
            stream,
            fut: None,
            eof: false,
            error,
            owner: None,
        }
    }

    /// Set an ordinary extractor's cumulative decoded byte limit before polling.
    ///
    /// A decoder constructed with an original owner may only tighten that owner's limit.
    pub fn limit(mut self, limit: usize) -> Self {
        if self.error.is_none() {
            self.error = self
                .decoder
                .as_mut()
                .and_then(|decoder| decoder.set_limit(limit).err());
        }
        self
    }

    /// Construct the ordinary decoder from the original content-encoding header.
    pub fn from_headers(stream: S, headers: &HeaderMap) -> Self {
        let encoding = headers
            .get(&CONTENT_ENCODING)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.parse().ok())
            .unwrap_or(ContentEncoding::Identity);
        Self::new(stream, encoding)
    }

    /// Bind decoded backing, cumulative size and real native task joins.
    /// Opaque codec workspace remains a separate backend admission duty.
    pub fn with_owner(
        stream: S,
        headers: &HeaderMap,
        owner: Output,
        maximum: usize,
    ) -> io::Result<Self> {
        owner.check_output()?;
        if maximum == 0 {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let encoding = headers
            .get(&CONTENT_ENCODING)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.parse().ok())
            .unwrap_or(ContentEncoding::Identity);
        let decoder = ContentDecoder::select(encoding, Some(owner.clone()), Some(maximum))?;
        Ok(Self {
            decoder,
            stream,
            fut: None,
            eof: false,
            error: None,
            owner: Some(owner),
        })
    }
}

/// The original decoded-size contract remains PayloadError::Overflow.
fn payload_error(error: io::Error) -> PayloadError {
    if error.kind() == io::ErrorKind::FileTooLarge {
        PayloadError::Overflow
    } else {
        error.into()
    }
}

impl<S> Stream for Decoder<S>
where
    S: Stream<Item = Result<Bytes, PayloadError>>,
{
    type Item = Result<Bytes, PayloadError>;

    fn poll_next(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let mut this = self.project();
        if *this.eof {
            return Poll::Ready(None);
        }
        let error = 'poll: loop {
            if let Some(error) = this.error.take() {
                break 'poll payload_error(error);
            }
            if let Some(owner) = this.owner.as_ref() {
                if let Err(error) = owner.poll_output(context) {
                    break 'poll payload_error(error);
                }
            }
            if let Some(work) = this.fut.as_mut() {
                let result = ready!(Pin::new(work).poll(context));
                drop(this.fut.take());
                let (chunk, decoder) = match result {
                    Ok(result) => result,
                    Err(error) => break 'poll payload_error(error),
                };
                *this.decoder = Some(decoder);
                if let Some(chunk) = chunk {
                    return Poll::Ready(Some(Ok(chunk)));
                }
            }
            match ready!(this.stream.as_mut().poll_next(context)) {
                Some(Err(error)) => break 'poll error,
                Some(Ok(chunk)) => {
                    if let Some(mut decoder) = this.decoder.take() {
                        if chunk.len() < MAX_CHUNK_SIZE_DECODE_IN_PLACE {
                            let chunk = match decoder.feed_data(chunk) {
                                Ok(chunk) => chunk,
                                Err(error) => break 'poll payload_error(error),
                            };
                            *this.decoder = Some(decoder);
                            if let Some(chunk) = chunk {
                                return Poll::Ready(Some(Ok(chunk)));
                            }
                        } else {
                            match DecodingWork::new(this.owner.as_ref(), decoder, chunk) {
                                Ok(work) => *this.fut = Some(work),
                                Err(error) => break 'poll payload_error(error),
                            }
                        }
                    } else {
                        return Poll::Ready(Some(Ok(chunk)));
                    }
                }
                None => {
                    *this.eof = true;
                    return match this.decoder.take() {
                        Some(mut decoder) => match decoder.feed_eof() {
                            Ok(Some(chunk)) => Poll::Ready(Some(Ok(chunk))),
                            Ok(None) => Poll::Ready(None),
                            Err(error) => break 'poll payload_error(error),
                        },
                        None => Poll::Ready(None),
                    };
                }
            }
        };
        *this.eof = true;
        if let Some(owner) = this.owner.as_ref() {
            // The original error is already selected; revocation cannot replace it.
            owner.cancel_output();
        }
        drop(this.fut.take());
        drop(this.decoder.take());
        Poll::Ready(Some(Err(error)))
    }
}

/// Managed jobs publish only after the producing host observes the actual join.
enum DecodingWork {
    Managed(ManagedWork),
    Ordinary(JoinHandle<io::Result<(Option<Bytes>, ContentDecoder)>>),
}

/// Abandonment revokes production while the host retains the actual native handle.
struct ManagedWork {
    registration: Option<AdmittedFuture<'static, io::Result<()>>>,
    result: BlockingResult<(Option<Bytes>, ContentDecoder)>,
    owner: Output,
    completed: bool,
}

impl DecodingWork {
    fn new(owner: Option<&Output>, mut decoder: ContentDecoder, chunk: Bytes) -> io::Result<Self> {
        if let Some(owner) = owner {
            owner.check_output()?;
            let (work, result) = BlockingWork::new(owner.allocation_budget(), move || {
                move || {
                    let chunk = decoder.feed_data(chunk)?;
                    Ok((chunk, decoder))
                }
            })?;
            let registration = owner.spawn_blocking(work)?;
            Ok(Self::Managed(ManagedWork {
                registration: Some(registration),
                result,
                owner: owner.clone(),
                completed: false,
            }))
        } else {
            Ok(Self::Ordinary(spawn_blocking(move || {
                let chunk = decoder.feed_data(chunk)?;
                Ok((chunk, decoder))
            })))
        }
    }
}

impl Future for DecodingWork {
    type Output = io::Result<(Option<Bytes>, ContentDecoder)>;

    fn poll(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Self::Output> {
        match self.get_mut() {
            Self::Managed(work) => {
                if let Some(registration) = work.registration.as_mut() {
                    ready!(Pin::new(registration).poll(context))?;
                    work.registration.take();
                }
                let result = ready!(Pin::new(&mut work.result).poll(context));
                work.completed = true;
                Poll::Ready(result)
            }
            Self::Ordinary(work) => {
                Poll::Ready(ready!(Pin::new(work).poll(context)).map_err(|_| {
                    io::Error::other("Blocking decoder task was cancelled unexpectedly")
                })?)
            }
        }
    }
}

impl Drop for ManagedWork {
    fn drop(&mut self) {
        if !self.completed {
            self.owner.cancel_output();
        }
    }
}

/// Concrete codec/control storage is admitted before its constructor runs.
enum State<T> {
    Ordinary(Box<T>),
    Managed(Buffer<Option<T>>),
}

impl<T> State<T> {
    fn new(owner: Option<&Output>, make: impl FnOnce() -> io::Result<T>) -> io::Result<Self> {
        match owner {
            Some(owner) => {
                let mut storage = Buffer::try_new(owner.allocation_budget(), 1, |_| None)?;
                let value = make()?;
                *storage.first_mut().ok_or(io::ErrorKind::InvalidData)? = Some(value);
                Ok(Self::Managed(storage))
            }
            None => make().map(|value| Self::Ordinary(Box::new(value))),
        }
    }

    fn get_mut(&mut self) -> io::Result<&mut T> {
        match self {
            Self::Ordinary(value) => Ok(value),
            Self::Managed(values) => values
                .first_mut()
                .and_then(Option::as_mut)
                .ok_or_else(|| io::ErrorKind::InvalidData.into()),
        }
    }

    /// Keep managed concrete storage alive until the consuming operation returns or unwinds.
    fn consume<R>(self, consume: impl FnOnce(T) -> io::Result<R>) -> io::Result<R> {
        match self {
            Self::Ordinary(value) => consume(*value),
            Self::Managed(mut values) => {
                let value = values
                    .first_mut()
                    .and_then(Option::take)
                    .ok_or(io::ErrorKind::InvalidData)?;
                let result = consume(value);
                drop(values);
                result
            }
        }
    }
}

/// Producing authority remains live until codec metadata and backing have retired.
struct ContentDecoder {
    codec: Option<Codec>,
    // Payload capacity remains reserved beyond codec/parser backing destruction.
    _staging: Option<ByteLease>,
    owner: Option<Output>,
    finished: bool,
    // Callback failure is published through the real join before outer cancellation.
    failed: bool,
}

enum Codec {
    #[cfg(feature = "compress-gzip")]
    Deflate(State<ZlibDecoder<Writer>>),
    #[cfg(feature = "compress-gzip")]
    Gzip(State<GzDecoder<Writer>>),
    #[cfg(feature = "compress-brotli")]
    Brotli(State<brotli::DecompressorWriter<Writer>>),
    #[cfg(feature = "compress-zstd")]
    Zstd(State<ZstdDecoder<'static, Writer>>),
}

impl ContentDecoder {
    /// Pass the extractor limit to the writer that admits each decoded chunk.
    fn set_limit(&mut self, limit: usize) -> io::Result<()> {
        let codec = self.codec.as_mut().ok_or(io::ErrorKind::InvalidData)?;
        let output = match codec {
            #[cfg(feature = "compress-gzip")]
            Codec::Gzip(decoder) => decoder.get_mut()?.get_mut(),
            #[cfg(feature = "compress-gzip")]
            Codec::Deflate(decoder) => decoder.get_mut()?.get_mut(),
            #[cfg(feature = "compress-brotli")]
            Codec::Brotli(decoder) => decoder.get_mut()?.get_mut(),
            #[cfg(feature = "compress-zstd")]
            Codec::Zstd(decoder) => decoder.get_mut()?.get_mut(),
        };
        output.limit = Some(if self.owner.is_some() {
            output.limit.map_or(limit, |admitted| admitted.min(limit))
        } else {
            limit
        });
        Ok(())
    }

    fn select(
        encoding: ContentEncoding,
        owner: Option<Output>,
        maximum: Option<usize>,
    ) -> io::Result<Option<Self>> {
        if let Some(owner) = &owner {
            owner.check_output()?;
        }
        #[cfg(feature = "compress-gzip")]
        let data_bytes = match encoding {
            ContentEncoding::Gzip => super::GZIP_DECODER_DATA_BYTES,
            ContentEncoding::Deflate => super::FLATE_BUFFER_BYTES,
            _ => 0,
        };
        #[cfg(not(feature = "compress-gzip"))]
        let data_bytes = 0;
        let staging = owner
            .as_ref()
            .filter(|_| data_bytes != 0)
            .map(|owner| {
                owner
                    .allocation_budget()
                    .reserve(data_bytes)
                    .ok_or(io::ErrorKind::OutOfMemory)
            })
            .transpose()?;
        let codec = match encoding {
            #[cfg(feature = "compress-brotli")]
            ContentEncoding::Brotli => Codec::Brotli(State::new(owner.as_ref(), || {
                Ok(brotli::DecompressorWriter::new(
                    Writer::new(owner.clone(), maximum)?,
                    8 * 1024,
                ))
            })?),
            #[cfg(feature = "compress-gzip")]
            ContentEncoding::Deflate => Codec::Deflate(State::new(owner.as_ref(), || {
                Ok(ZlibDecoder::new(Writer::new(owner.clone(), maximum)?))
            })?),
            #[cfg(feature = "compress-gzip")]
            ContentEncoding::Gzip => Codec::Gzip(State::new(owner.as_ref(), || {
                Ok(GzDecoder::new(Writer::new(owner.clone(), maximum)?))
            })?),
            #[cfg(feature = "compress-zstd")]
            ContentEncoding::Zstd => Codec::Zstd(State::new(owner.as_ref(), || {
                ZstdDecoder::new(Writer::new(owner.clone(), maximum)?)
            })?),
            _ => return Ok(None),
        };
        Ok(Some(Self {
            codec: Some(codec),
            _staging: staging,
            owner,
            finished: false,
            failed: false,
        }))
    }

    fn feed_eof(&mut self) -> io::Result<Option<Bytes>> {
        let result = (|| {
            if self.failed {
                return Err(io::ErrorKind::BrokenPipe.into());
            }
            if let Some(owner) = &self.owner {
                owner.check_output()?;
            }
            let codec = self.codec.take().ok_or(io::ErrorKind::BrokenPipe)?;
            let bytes = match codec {
                #[cfg(feature = "compress-brotli")]
                Codec::Brotli(decoder) => decoder.consume(|mut decoder| {
                    decoder.flush()?;
                    decoder.get_mut().take()
                }),
                #[cfg(feature = "compress-gzip")]
                Codec::Gzip(decoder) => decoder.consume(|decoder| decoder.finish()?.finish()),
                #[cfg(feature = "compress-gzip")]
                Codec::Deflate(decoder) => decoder.consume(|decoder| decoder.finish()?.finish()),
                #[cfg(feature = "compress-zstd")]
                Codec::Zstd(decoder) => decoder.consume(|mut decoder| {
                    decoder.flush()?;
                    decoder.get_mut().take()
                }),
            }?;
            self.finished = true;
            Ok((!bytes.is_empty()).then_some(bytes))
        })();
        self.failed |= result.is_err();
        result
    }

    fn feed_data(&mut self, data: Bytes) -> io::Result<Option<Bytes>> {
        let result = (|| {
            if self.failed {
                return Err(io::ErrorKind::BrokenPipe.into());
            }
            if let Some(owner) = &self.owner {
                owner.check_output()?;
            }
            let bytes = match self.codec.as_mut().ok_or(io::ErrorKind::BrokenPipe)? {
                #[cfg(feature = "compress-brotli")]
                Codec::Brotli(decoder) => {
                    let decoder = decoder.get_mut()?;
                    decoder.write_all(&data)?;
                    decoder.flush()?;
                    decoder.get_mut().take()?
                }
                #[cfg(feature = "compress-gzip")]
                Codec::Gzip(decoder) => {
                    let decoder = decoder.get_mut()?;
                    decoder.write_all(&data)?;
                    decoder.flush()?;
                    decoder.get_mut().take()?
                }
                #[cfg(feature = "compress-gzip")]
                Codec::Deflate(decoder) => {
                    let decoder = decoder.get_mut()?;
                    decoder.write_all(&data)?;
                    decoder.flush()?;
                    decoder.get_mut().take()?
                }
                #[cfg(feature = "compress-zstd")]
                Codec::Zstd(decoder) => {
                    let decoder = decoder.get_mut()?;
                    decoder.write_all(&data)?;
                    decoder.flush()?;
                    decoder.get_mut().take()?
                }
            };
            Ok((!bytes.is_empty()).then_some(bytes))
        })();
        self.failed |= result.is_err();
        result
    }
}

impl Drop for ContentDecoder {
    fn drop(&mut self) {
        if !self.finished && !self.failed {
            if let Some(owner) = &self.owner {
                owner.cancel_output();
            }
        }
        if let Some(codec) = self.codec.take() {
            let retired: io::Result<()> = match codec {
                #[cfg(feature = "compress-gzip")]
                Codec::Gzip(decoder) => decoder.consume(|decoder| {
                    decoder.abort();
                    Ok(())
                }),
                #[cfg(feature = "compress-gzip")]
                Codec::Deflate(decoder) => decoder.consume(|decoder| {
                    decoder.abort();
                    Ok(())
                }),
                #[cfg(feature = "compress-brotli")]
                Codec::Brotli(decoder) => {
                    drop(decoder);
                    Ok(())
                }
                #[cfg(feature = "compress-zstd")]
                Codec::Zstd(decoder) => {
                    drop(decoder);
                    Ok(())
                }
            };
            if let Err(error) = retired {
                tracing::error!(%error, "decoder concrete storage was already consumed");
            }
        }
        // Both the native data and managed concrete State storage are now gone.
        drop(self._staging.take());
    }
}
