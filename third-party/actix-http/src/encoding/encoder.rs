//! Stream encoders.

use std::{
    error::Error as StdError,
    future::Future,
    io::{self, Write as _},
    pin::Pin,
    task::{Context, Poll},
};

use bytes::Bytes;
use derive_more::Display;
#[cfg(feature = "compress-gzip")]
use flate2::write::{GzEncoder, ZlibEncoder};
use futures_core::ready;
use ng_gateway_runtime::admission::{
    blocking::{BlockingResult, BlockingWork},
    future::AdmittedFuture,
    output::Output,
    ByteLease,
};
use pin_project_lite::pin_project;
use tokio::task::{spawn_blocking, JoinHandle};
use tracing::trace;
#[cfg(feature = "compress-zstd")]
use zstd::stream::write::Encoder as ZstdEncoder;

use super::Writer;
use crate::{
    body::{self, BodySize, MessageBody},
    header::{self, ContentEncoding, HeaderValue, CONTENT_ENCODING},
    ResponseHead, StatusCode,
};

const MAX_CHUNK_SIZE_ENCODE_IN_PLACE: usize = 1024;

pin_project! {
    /// Response body that compresses chunks using a content encoding.
    ///
    /// Implements [`MessageBody`] and reports [`BodySize::Stream`] when compression is enabled.
    /// Buffered output is flushed when the underlying body returns [`Poll::Pending`], and the
    /// compressed stream is finalized when the body ends.
    ///
    /// See [`Encoder::response`] for conditions that skip compression and the
    /// [module-level docs](crate::encoding) for supported encodings and runtime requirements.
    pub struct Encoder<B> {
        #[pin]
        body: EncoderBody<B>,
        encoder: Option<ContentEncoder>,
        fut: Option<EncodingWork>,
        needs_flush: bool,
        eof: bool,
        failed: bool,
        error: Option<io::Error>,
        owner: Option<Output>,
    }
}

impl<B: MessageBody> Encoder<B> {
    fn none() -> Self {
        Encoder {
            body: EncoderBody::None {
                body: body::None::new(),
            },
            encoder: None,
            fut: None,
            needs_flush: false,
            eof: true,
            failed: false,
            error: None,
            owner: None,
        }
    }

    fn empty() -> Self {
        Encoder {
            body: EncoderBody::Full { body: Bytes::new() },
            encoder: None,
            fut: None,
            needs_flush: false,
            eof: true,
            failed: false,
            error: None,
            owner: None,
        }
    }

    /// Constructs a response body encoder and updates the response head if compression is enabled.
    ///
    /// Compression is skipped when:
    ///
    /// - The body size is [`BodySize::None`] or [`BodySize::Sized(0)`](BodySize::Sized).
    /// - The response already has a `Content-Encoding` header.
    /// - The response status is 101 Switching Protocols, 204 No Content, or 206 Partial Content.
    /// - `encoding` is [`ContentEncoding::Identity`] or its codec feature is disabled.
    ///
    /// Otherwise, sets `Content-Encoding`, appends `accept-encoding` to `Vary`, and enables chunked
    /// transfer encoding in the response head. Existing `Content-Length` headers are not removed.
    ///
    /// The caller must select `encoding`; this method does not negotiate `Accept-Encoding`.
    pub fn response(encoding: ContentEncoding, head: &mut ResponseHead, body: B) -> Self {
        // no need to compress empty bodies
        match body.size() {
            BodySize::None => return Self::none(),
            BodySize::Sized(0) => return Self::empty(),
            _ => {}
        }

        let should_encode = !(head.headers().contains_key(&CONTENT_ENCODING)
            || head.status == StatusCode::SWITCHING_PROTOCOLS
            || head.status == StatusCode::NO_CONTENT
            || head.status == StatusCode::PARTIAL_CONTENT
            || encoding == ContentEncoding::Identity);

        let body = match body.try_into_bytes() {
            Ok(body) => EncoderBody::Full { body },
            Err(body) => EncoderBody::Stream { body },
        };

        let owner = head.output_owner.clone();
        let (encoder, error) = if should_encode {
            match ContentEncoder::select(encoding, owner.clone()) {
                Ok(Some(encoder)) => {
                    head.prepare_compression_headers(encoding);
                    (Some(encoder), None)
                }
                Ok(None) => (None, None),
                Err(error) => (None, Some(error)),
            }
        } else {
            (None, None)
        };
        Encoder {
            body,
            encoder,
            fut: None,
            needs_flush: false,
            eof: false,
            failed: false,
            error,
            owner,
        }
    }
}

pin_project! {
    #[project = EncoderBodyProj]
    enum EncoderBody<B> {
        None { body: body::None },
        Full { body: Bytes },
        Stream { #[pin] body: B },
    }
}

impl<B> MessageBody for EncoderBody<B>
where
    B: MessageBody,
{
    type Error = EncoderError;

    #[inline]
    fn size(&self) -> BodySize {
        match self {
            EncoderBody::None { body } => body.size(),
            EncoderBody::Full { body } => body.size(),
            EncoderBody::Stream { body } => body.size(),
        }
    }

    fn poll_next(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Bytes, Self::Error>>> {
        match self.project() {
            EncoderBodyProj::None { body } => {
                Pin::new(body).poll_next(cx).map_err(|err| match err {})
            }
            EncoderBodyProj::Full { body } => {
                Pin::new(body).poll_next(cx).map_err(|err| match err {})
            }
            EncoderBodyProj::Stream { body } => body
                .poll_next(cx)
                .map_err(|err| EncoderError::Body(err.into())),
        }
    }

    #[inline]
    fn try_into_bytes(self) -> Result<Bytes, Self>
    where
        Self: Sized,
    {
        match self {
            EncoderBody::None { body } => Ok(body.try_into_bytes().unwrap()),
            EncoderBody::Full { body } => Ok(body.try_into_bytes().unwrap()),
            _ => Err(self),
        }
    }
}

impl<B> MessageBody for Encoder<B>
where
    B: MessageBody,
{
    type Error = EncoderError;

    #[inline]
    fn size(&self) -> BodySize {
        if self.encoder.is_some() || self.fut.is_some() || self.error.is_some() || self.failed {
            BodySize::Stream
        } else {
            self.body.size()
        }
    }

    fn poll_next(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Bytes, Self::Error>>> {
        let mut this = self.project();
        if *this.eof {
            return Poll::Ready(None);
        }
        let error = 'poll: loop {
            if let Some(error) = this.error.take() {
                break 'poll EncoderError::Io(error);
            }
            if let Some(owner) = this.owner.as_ref() {
                if let Err(error) = owner.poll_output(cx) {
                    break 'poll EncoderError::Io(error);
                }
            }
            if let Some(fut) = this.fut.as_mut() {
                let result = ready!(Pin::new(fut).poll(cx));
                drop(this.fut.take());
                let mut encoder = match result {
                    Ok(encoder) => encoder,
                    Err(error) => break 'poll EncoderError::Io(error),
                };
                let chunk = match encoder.take() {
                    Ok(chunk) => chunk,
                    Err(error) => break 'poll EncoderError::Io(error),
                };
                *this.encoder = Some(encoder);
                if !chunk.is_empty() {
                    return Poll::Ready(Some(Ok(chunk)));
                }
            }
            let result = match this.body.as_mut().poll_next(cx) {
                Poll::Ready(result) => result,
                Poll::Pending => {
                    if *this.needs_flush {
                        if let Some(encoder) = this.encoder.as_mut() {
                            if let Err(error) = encoder.flush() {
                                break 'poll EncoderError::Io(error);
                            }
                            *this.needs_flush = false;
                            let chunk = match encoder.take() {
                                Ok(chunk) => chunk,
                                Err(error) => break 'poll EncoderError::Io(error),
                            };
                            if !chunk.is_empty() {
                                return Poll::Ready(Some(Ok(chunk)));
                            }
                        }
                    }
                    return Poll::Pending;
                }
            };
            match result {
                Some(Err(error)) => break 'poll error,
                Some(Ok(chunk)) => {
                    if let Some(mut encoder) = this.encoder.take() {
                        *this.needs_flush |= !chunk.is_empty();
                        if chunk.len() < MAX_CHUNK_SIZE_ENCODE_IN_PLACE {
                            if let Err(error) = encoder.write(&chunk) {
                                break 'poll EncoderError::Io(error);
                            }
                            let chunk = match encoder.take() {
                                Ok(chunk) => chunk,
                                Err(error) => break 'poll EncoderError::Io(error),
                            };
                            *this.encoder = Some(encoder);
                            if !chunk.is_empty() {
                                return Poll::Ready(Some(Ok(chunk)));
                            }
                        } else {
                            match EncodingWork::new(this.owner.as_ref(), encoder, chunk) {
                                Ok(work) => *this.fut = Some(work),
                                Err(error) => break 'poll EncoderError::Io(error),
                            }
                        }
                    } else {
                        return Poll::Ready(Some(Ok(chunk)));
                    }
                }
                None => {
                    *this.eof = true;
                    return match this.encoder.take() {
                        Some(encoder) => match encoder.finish() {
                            Ok(chunk) if chunk.is_empty() => Poll::Ready(None),
                            Ok(chunk) => Poll::Ready(Some(Ok(chunk))),
                            Err(error) => break 'poll EncoderError::Io(error),
                        },
                        None => Poll::Ready(None),
                    };
                }
            }
        };
        *this.eof = true;
        *this.failed = true;
        drop(this.fut.take());
        drop(this.encoder.take());
        Poll::Ready(Some(Err(error)))
    }

    #[inline]
    fn try_into_bytes(mut self) -> Result<Bytes, Self>
    where
        Self: Sized,
    {
        if self.encoder.is_some() || self.fut.is_some() || self.error.is_some() || self.failed {
            Err(self)
        } else {
            match self.body.try_into_bytes() {
                Ok(body) => Ok(body),
                Err(body) => {
                    self.body = body;
                    Err(self)
                }
            }
        }
    }
}

/// Managed work is submitted to the producing host; ordinary bootstrap keeps its runtime owner.
enum EncodingWork {
    Managed(ManagedWork),
    Ordinary(JoinHandle<io::Result<ContentEncoder>>),
}

/// Abandonment cancels the original invocation while the host retains its actual native task.
struct ManagedWork {
    registration: Option<AdmittedFuture<'static, io::Result<()>>>,
    result: BlockingResult<ContentEncoder>,
    owner: Output,
    completed: bool,
}

impl EncodingWork {
    /// Admit actual captures and result storage before callback creation or host submission.
    fn new(owner: Option<&Output>, mut encoder: ContentEncoder, chunk: Bytes) -> io::Result<Self> {
        if let Some(owner) = owner {
            owner.check_output()?;
            let (work, result) = BlockingWork::new(owner.allocation_budget(), move || {
                move || {
                    encoder.write(&chunk)?;
                    Ok(encoder)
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
                encoder.write(&chunk)?;
                Ok(encoder)
            })))
        }
    }
}

impl Future for EncodingWork {
    type Output = io::Result<ContentEncoder>;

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
            Self::Ordinary(work) => Poll::Ready(
                ready!(Pin::new(work).poll(context))
                    .map_err(|_| io::Error::other("Blocking task was cancelled unexpectedly"))?,
            ),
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

impl ResponseHead {
    /// Publish the selected coding while preserving existing Vary fields.
    fn prepare_compression_headers(&mut self, encoding: ContentEncoding) {
        if self.headers().contains_key(header::CONTENT_ENCODING) {
            return;
        }
        self.headers_mut()
            .insert(header::CONTENT_ENCODING, encoding.to_header_value());
        self.headers_mut()
            .append(header::VARY, HeaderValue::from_static("accept-encoding"));
        self.no_chunking(false);
    }
}

#[cfg(test)]
mod header_publication_tests {
    use crate::{
        header::{ContentEncoding, HeaderValue, CONTENT_ENCODING, VARY},
        ResponseHead, StatusCode,
    };

    #[test]
    fn compression_fields_preserve_vary_values_and_unrelated_headers() {
        let mut head = ResponseHead::new(StatusCode::OK);
        head.headers.insert(
            "x-kept".parse().expect("static name"),
            HeaderValue::from_static("retained"),
        );
        head.headers
            .append(VARY, HeaderValue::from_static("origin"));
        head.prepare_compression_headers(ContentEncoding::Gzip);
        assert_eq!(
            head.headers.get(CONTENT_ENCODING),
            Some(&HeaderValue::from_static("gzip"))
        );
        assert!(head
            .headers
            .get_all(VARY)
            .map(HeaderValue::as_bytes)
            .eq([b"origin".as_slice(), b"accept-encoding".as_slice()]));
        assert_eq!(
            head.headers.get("x-kept"),
            Some(&HeaderValue::from_static("retained"))
        );
        assert!(head.chunked());
    }
}

struct ContentEncoder {
    codec: Option<Codec>,
    // Real codec payload backing retires before this source-bound capacity reservation.
    _staging: Option<ByteLease>,
    // Keep original authority through native state and underlying writer destruction.
    owner: Option<Output>,
}

enum Codec {
    #[cfg(feature = "compress-gzip")]
    Deflate(ZlibEncoder<Writer>),
    #[cfg(feature = "compress-gzip")]
    Gzip(GzEncoder<Writer>),
    #[cfg(feature = "compress-brotli")]
    Brotli(Box<brotli::CompressorWriter<Writer>>),
    #[cfg(feature = "compress-brotli")]
    AdmittedBrotli(ng_gateway_compression::brotli::stream::BrotliWriter<Writer>),
    #[cfg(feature = "compress-zstd")]
    Zstd(ZstdEncoder<'static, Writer>),
    #[cfg(feature = "compress-zstd")]
    AdmittedZstd(ng_gateway_compression::native_zstd::stream::ZstdWriter<Writer>),
}

impl ContentEncoder {
    fn select(encoding: ContentEncoding, owner: Option<Output>) -> io::Result<Option<Self>> {
        if let Some(owner) = &owner {
            owner.check_output()?;
        }
        let retained = owner.clone();
        #[cfg(feature = "compress-gzip")]
        let data_bytes = match encoding {
            ContentEncoding::Gzip => super::GZIP_ENCODER_DATA_BYTES,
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
            #[cfg(feature = "compress-gzip")]
            ContentEncoding::Deflate => {
                let writer = Writer::new(owner, None)?;
                let encoder = ZlibEncoder::new(writer, flate2::Compression::fast());
                Codec::Deflate(encoder)
            }
            #[cfg(feature = "compress-gzip")]
            ContentEncoding::Gzip => {
                let writer = Writer::new(owner, None)?;
                let encoder = GzEncoder::new(writer, flate2::Compression::fast());
                Codec::Gzip(encoder)
            }
            #[cfg(feature = "compress-brotli")]
            ContentEncoding::Brotli => {
                let writer = Writer::new(owner, None)?;
                match retained.as_ref() {
                    Some(owner) => Codec::AdmittedBrotli(
                        ng_gateway_compression::brotli::stream::BrotliWriter::new_admitted(
                            writer,
                            owner.allocation_budget(),
                        )?,
                    ),
                    None => Codec::Brotli(Box::new(brotli::CompressorWriter::new(
                        writer,
                        32 * 1024,
                        3,
                        22,
                    ))),
                }
            }
            #[cfg(feature = "compress-zstd")]
            ContentEncoding::Zstd => {
                let writer = Writer::new(owner, None)?;
                match retained.as_ref() {
                    Some(owner) => Codec::AdmittedZstd(
                        ng_gateway_compression::native_zstd::stream::ZstdWriter::new_admitted(
                            writer,
                            owner.allocation_budget(),
                        )?,
                    ),
                    None => Codec::Zstd(ZstdEncoder::new(writer, 3)?),
                }
            }
            _ => return Ok(None),
        };
        Ok(Some(Self {
            codec: Some(codec),
            _staging: staging,
            owner: retained,
        }))
    }

    /// Reject use after the native state has been consumed for completion or teardown.
    fn codec_mut(&mut self) -> io::Result<&mut Codec> {
        self.codec
            .as_mut()
            .ok_or_else(|| io::ErrorKind::BrokenPipe.into())
    }

    pub(crate) fn take(&mut self) -> io::Result<Bytes> {
        self.check_output()?;
        match self.codec_mut()? {
            #[cfg(feature = "compress-brotli")]
            Codec::Brotli(encoder) => encoder.get_mut().take(),
            #[cfg(feature = "compress-brotli")]
            Codec::AdmittedBrotli(encoder) => encoder.get_mut().take(),
            #[cfg(feature = "compress-gzip")]
            Codec::Deflate(encoder) => encoder.get_mut().take(),
            #[cfg(feature = "compress-gzip")]
            Codec::Gzip(encoder) => encoder.get_mut().take(),
            #[cfg(feature = "compress-zstd")]
            Codec::Zstd(encoder) => encoder.get_mut().take(),
            #[cfg(feature = "compress-zstd")]
            Codec::AdmittedZstd(encoder) => encoder.get_mut().take(),
        }
    }

    fn check_output(&self) -> io::Result<()> {
        if let Some(owner) = self.owner.as_ref() {
            owner.check_output()?;
        }
        Ok(())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.check_output()?;
        match self.codec_mut()? {
            #[cfg(feature = "compress-brotli")]
            Codec::Brotli(encoder) => encoder.flush(),
            #[cfg(feature = "compress-brotli")]
            Codec::AdmittedBrotli(encoder) => encoder.flush(),
            #[cfg(feature = "compress-gzip")]
            Codec::Gzip(encoder) => encoder.flush(),
            #[cfg(feature = "compress-gzip")]
            Codec::Deflate(encoder) => encoder.flush(),
            #[cfg(feature = "compress-zstd")]
            Codec::Zstd(encoder) => encoder.flush(),
            #[cfg(feature = "compress-zstd")]
            Codec::AdmittedZstd(encoder) => encoder.flush(),
        }
    }

    fn finish(mut self) -> io::Result<Bytes> {
        self.check_output()?;
        let codec = self.codec.take().ok_or(io::ErrorKind::BrokenPipe)?;
        match codec {
            #[cfg(feature = "compress-brotli")]
            Codec::Brotli(mut encoder) => {
                encoder.flush()?;
                encoder.into_inner().finish()
            }
            #[cfg(feature = "compress-brotli")]
            Codec::AdmittedBrotli(encoder) => encoder.finish()?.finish(),
            #[cfg(feature = "compress-gzip")]
            Codec::Gzip(encoder) => encoder.finish()?.finish(),
            #[cfg(feature = "compress-gzip")]
            Codec::Deflate(encoder) => encoder.finish()?.finish(),
            #[cfg(feature = "compress-zstd")]
            Codec::Zstd(encoder) => encoder.finish()?.finish(),
            #[cfg(feature = "compress-zstd")]
            Codec::AdmittedZstd(encoder) => encoder.finish()?.finish(),
        }
    }

    fn write(&mut self, data: &[u8]) -> io::Result<()> {
        self.check_output()?;
        let result = match self.codec_mut()? {
            #[cfg(feature = "compress-brotli")]
            Codec::Brotli(encoder) => encoder.write_all(data),
            #[cfg(feature = "compress-brotli")]
            Codec::AdmittedBrotli(encoder) => encoder.write_all(data),
            #[cfg(feature = "compress-gzip")]
            Codec::Gzip(encoder) => encoder.write_all(data),
            #[cfg(feature = "compress-gzip")]
            Codec::Deflate(encoder) => encoder.write_all(data),
            #[cfg(feature = "compress-zstd")]
            Codec::Zstd(encoder) => encoder.write_all(data),
            #[cfg(feature = "compress-zstd")]
            Codec::AdmittedZstd(encoder) => encoder.write_all(data),
        };
        if let Err(error) = &result {
            trace!("Error encoding response data: {}", error);
        }
        result
    }
}

impl ContentEncoder {
    fn discard(&mut self) {
        if let Some(codec) = self.codec.take() {
            match codec {
                #[cfg(feature = "compress-gzip")]
                Codec::Gzip(encoder) => encoder.abort(),
                #[cfg(feature = "compress-gzip")]
                Codec::Deflate(encoder) => encoder.abort(),
                #[cfg(feature = "compress-brotli")]
                Codec::Brotli(encoder) => drop(encoder),
                #[cfg(feature = "compress-brotli")]
                Codec::AdmittedBrotli(encoder) => drop(encoder),
                #[cfg(feature = "compress-zstd")]
                Codec::Zstd(encoder) => drop(encoder),
                #[cfg(feature = "compress-zstd")]
                Codec::AdmittedZstd(encoder) => drop(encoder),
            }
        }
        drop(self._staging.take());
    }
}

impl Drop for ContentEncoder {
    fn drop(&mut self) {
        self.discard();
    }
}

/// Error returned while reading or compressing a response body.
#[derive(Debug, Display)]
#[non_exhaustive]
pub enum EncoderError {
    /// Wrapped body stream error.
    #[display("body")]
    Body(Box<dyn StdError>),

    /// Generic I/O error.
    #[display("io")]
    Io(io::Error),
}

impl StdError for EncoderError {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        match self {
            EncoderError::Body(err) => Some(&**err),
            EncoderError::Io(err) => Some(err),
        }
    }
}

impl From<EncoderError> for crate::Error {
    fn from(err: EncoderError) -> Self {
        crate::Error::new_encoder().with_cause(err)
    }
}

#[cfg(all(test, feature = "compress-gzip"))]
mod destruction_tests {
    use super::*;
    use ng_gateway_runtime::admission::{
        blocking::BlockingWork, future::AdmittedFuture, output::OutputOwner, ByteBudget,
    };
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };

    #[derive(Debug)]
    struct Observer {
        budget: ByteBudget,
        checkpoints: Arc<AtomicUsize>,
    }
    impl OutputOwner for Observer {
        fn check_output(&self) -> io::Result<()> {
            self.checkpoints.fetch_add(1, Ordering::AcqRel);
            Ok(())
        }
        fn poll_output(&self, _: &mut Context<'_>) -> io::Result<()> {
            self.check_output()
        }
        fn allocation_budget(&self) -> &ByteBudget {
            &self.budget
        }
        fn spawn_blocking(
            &self,
            _work: BlockingWork,
        ) -> io::Result<AdmittedFuture<'static, io::Result<()>>> {
            Err(io::ErrorKind::Unsupported.into())
        }
        fn cancel_output(&self) {}
    }
    fn check_discard(encoding: ContentEncoding) -> io::Result<()> {
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(4 * 1024 * 1024).expect("test quota total"))
                .expect("test budget admission")
        };
        let checkpoints = Arc::new(AtomicUsize::new(0));
        let output = Output::new(Observer {
            budget: budget.clone(),
            checkpoints: Arc::clone(&checkpoints),
        })?;
        let mut encoder =
            ContentEncoder::select(encoding, Some(output))?.ok_or(io::ErrorKind::Unsupported)?;
        encoder.write(&[b'q'; 4096])?;
        let before = checkpoints.load(Ordering::Acquire);
        drop(encoder);
        let after = checkpoints.load(Ordering::Acquire);
        assert_eq!(
            after, before,
            "discard ran codec finalization and called its original output writer"
        );
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }
    #[test]
    fn gzip_discard_does_not_finish_or_write() -> io::Result<()> {
        check_discard(ContentEncoding::Gzip)
    }
    #[test]
    fn deflate_discard_does_not_finish_or_write() -> io::Result<()> {
        check_discard(ContentEncoding::Deflate)
    }

    #[cfg(feature = "compress-brotli")]
    #[test]
    fn brotli_discard_does_not_finish_or_write() -> io::Result<()> {
        check_discard(ContentEncoding::Brotli)
    }

    /// Staging refusal precedes codec construction and keeps the original domain healthy.
    #[test]
    fn data_capacity_refusal_recovers_in_the_original_output_domain() -> io::Result<()> {
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(1024 * 1024).expect("test quota total"))
                .expect("test budget admission")
        };
        let output = Output::new(Observer {
            budget: budget.clone(),
            checkpoints: Arc::new(AtomicUsize::new(0)),
        })?;
        let baseline = budget.used_bytes();
        for encoding in [ContentEncoding::Gzip, ContentEncoding::Deflate] {
            let required = if encoding == ContentEncoding::Gzip {
                super::super::GZIP_ENCODER_DATA_BYTES
            } else {
                super::super::FLATE_BUFFER_BYTES
            };
            let pressure = budget
                .reserve(budget.limit() - baseline - (required - 1))
                .ok_or(io::ErrorKind::OutOfMemory)?;
            assert!(matches!(
                ContentEncoder::select(encoding, Some(output.clone())),
                Err(error) if error.kind() == io::ErrorKind::OutOfMemory
            ));
            assert_eq!(budget.used_bytes(), baseline + pressure.bytes());
            drop(pressure);
            let mut encoder = ContentEncoder::select(encoding, Some(output.clone()))?
                .ok_or(io::ErrorKind::Unsupported)?;
            encoder.write(b"same original output domain after native refusal")?;
            drop(encoder);
            assert_eq!(budget.used_bytes(), baseline);
        }
        drop(output);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }

    #[cfg(feature = "compress-zstd")]
    #[test]
    fn zstd_static_streaming_quota_recovery_output_aliases_and_discard() -> io::Result<()> {
        let required =
            ng_gateway_compression::native_zstd::stream::ZstdWriter::<Writer>::allocation_bytes()?;
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(
                root.checked_add(required + 1024 * 1024)
                    .expect("test quota total"),
            )
            .expect("test budget admission")
        };
        let checkpoints = Arc::new(AtomicUsize::new(0));
        let output = Output::new(Observer {
            budget: budget.clone(),
            checkpoints: Arc::clone(&checkpoints),
        })?;
        let baseline = budget.used_bytes();
        let pressure = budget
            .reserve(budget.limit() - baseline - 64 * 1024)
            .ok_or(io::ErrorKind::OutOfMemory)?;
        assert!(matches!(
            ContentEncoder::select(ContentEncoding::Zstd, Some(output.clone())),
            Err(error) if error.kind() == io::ErrorKind::OutOfMemory
        ));
        assert_eq!(budget.used_bytes(), baseline + pressure.bytes());
        drop(pressure);
        let mut encoder = ContentEncoder::select(ContentEncoding::Zstd, Some(output.clone()))?
            .ok_or(io::ErrorKind::Unsupported)?;
        assert!(matches!(encoder.codec, Some(Codec::AdmittedZstd(_))));
        encoder.write(b"actual admitted streaming caller before flush")?;
        encoder.flush()?;
        let first = encoder.take()?;
        let alias = first.clone();
        encoder.write(b" and after flush")?;
        let last = encoder.finish()?;
        let mut encoded = first.to_vec();
        encoded.extend_from_slice(&last);
        assert_eq!(
            zstd::stream::decode_all(encoded.as_slice())?,
            b"actual admitted streaming caller before flush and after flush"
        );
        drop(first);
        drop(last);
        assert!(
            budget.used_bytes() > baseline,
            "output alias refunded its backing"
        );
        drop(alias);
        assert_eq!(budget.used_bytes(), baseline);
        let mut abandoned = ContentEncoder::select(ContentEncoding::Zstd, Some(output.clone()))?
            .ok_or(io::ErrorKind::Unsupported)?;
        abandoned.write(&[b'q'; 4096])?;
        let before = checkpoints.load(Ordering::Acquire);
        drop(abandoned);
        assert_eq!(checkpoints.load(Ordering::Acquire), before);
        assert_eq!(budget.used_bytes(), baseline);
        drop(output);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }

    #[cfg(feature = "compress-brotli")]
    #[test]
    fn brotli_workspace_refusal_recovery_and_output_aliases_keep_original_domain() -> io::Result<()>
    {
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(
                root.checked_add(16 * 1024 * 1024)
                    .expect("test quota total"),
            )
            .expect("test budget admission")
        };
        let output = Output::new(Observer {
            budget: budget.clone(),
            checkpoints: Arc::new(AtomicUsize::new(0)),
        })?;
        let baseline = budget.used_bytes();
        let mut refused = ContentEncoder::select(ContentEncoding::Brotli, Some(output.clone()))?
            .ok_or(io::ErrorKind::Unsupported)?;
        assert!(matches!(refused.codec, Some(Codec::AdmittedBrotli(_))));
        let pressure = budget
            .reserve(budget.limit() - budget.used_bytes())
            .ok_or(io::ErrorKind::OutOfMemory)?;
        assert!(
            matches!(refused.write(b"real native ring refusal"), Err(e) if e.kind() == io::ErrorKind::OutOfMemory)
        );
        drop(refused);
        assert_eq!(budget.used_bytes(), baseline + pressure.bytes());
        drop(pressure);
        let mut encoder = ContentEncoder::select(ContentEncoding::Brotli, Some(output.clone()))?
            .ok_or(io::ErrorKind::Unsupported)?;
        encoder.write(b"native Brotli before flush")?;
        encoder.flush()?;
        let first = encoder.take()?;
        let alias = first.clone();
        encoder.write(b" and after flush")?;
        let last = encoder.finish()?;
        let mut encoded = first.to_vec();
        encoded.extend_from_slice(&last);
        let mut decoded = Vec::new();
        std::io::Read::read_to_end(
            &mut brotli::Decompressor::new(encoded.as_slice(), 4096),
            &mut decoded,
        )?;
        assert_eq!(decoded, b"native Brotli before flush and after flush");
        drop(first);
        drop(last);
        assert!(
            budget.used_bytes() > baseline,
            "last output alias released early"
        );
        drop(alias);
        assert_eq!(budget.used_bytes(), baseline);
        drop(output);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }
}
