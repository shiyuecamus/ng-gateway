//! Original-domain backing and final output-alias regressions.

use super::{encoder::EncoderError, Encoder, Writer};
use crate::{
    body::{BodySize, MessageBody},
    header::ContentEncoding,
    ResponseHead, StatusCode,
};
use bytes::Bytes;
use ng_gateway_runtime::admission::{
    blocking::{BlockingCompletion, BlockingJob, BlockingWork},
    future::AdmittedFuture,
    output::{Output, OutputOwner},
    ByteBudget,
};
#[cfg(feature = "compress-gzip")]
use std::sync::Mutex;
use std::{
    io::{self, Write},
    pin::Pin,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    task::{Context, Poll, Waker},
};
#[cfg(feature = "compress-gzip")]
use tokio::task::JoinSet;

/// Hold a real native task before callback entry, independently of receiver lifetime.
#[cfg(feature = "compress-gzip")]
#[derive(Debug)]
struct BlockingGate {
    started: tokio::sync::oneshot::Sender<()>,
    released: std::sync::mpsc::Receiver<()>,
}

/// Test host owns the actual tasks accepted by the production encoder's Output hook.
#[cfg(feature = "compress-gzip")]
#[derive(Debug)]
struct NativeHost {
    observer: Arc<Owner>,
    tasks: Arc<Mutex<JoinSet<()>>>,
    gate: Mutex<Option<BlockingGate>>,
}
#[cfg(feature = "compress-gzip")]
impl OutputOwner for NativeHost {
    fn check_output(&self) -> io::Result<()> {
        self.observer.check_output()
    }
    fn poll_output(&self, _: &mut Context<'_>) -> io::Result<()> {
        self.check_output()
    }
    fn allocation_budget(&self) -> &ByteBudget {
        &self.observer.budget
    }
    fn cancel_output(&self) {
        self.observer.cancel_output();
    }
    fn spawn_blocking(
        &self,
        work: BlockingWork,
    ) -> io::Result<AdmittedFuture<'static, io::Result<()>>> {
        if !work.is_admitted_by(self.allocation_budget()) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let observer = Arc::clone(&self.observer);
        let tasks = Arc::clone(&self.tasks);
        let gate = self.gate.lock().map_err(|_| io::ErrorKind::Other)?.take();
        AdmittedFuture::new(self.allocation_budget(), move || async move {
            observer.check_output()?;
            tasks
                .lock()
                .map_err(|_| io::ErrorKind::Other)?
                .spawn_blocking(move || {
                    let _observer = observer;
                    if let Some(gate) = gate {
                        gate.started
                            .send(())
                            .expect("native test receiver is waiting");
                        gate.released
                            .recv()
                            .expect("native test host releases its task");
                    }
                    let (job, completed): (BlockingJob, BlockingCompletion) = work.into();
                    job.run();
                    completed.finish();
                });
            Ok(())
        })
        .ok_or_else(|| io::ErrorKind::OutOfMemory.into())
    }
}

/// Dropping the actual managed Encoder cancels original authority and cannot detach native work.
#[cfg(feature = "compress-gzip")]
#[tokio::test]
async fn managed_encoder_abandonment_retains_real_native_work_until_host_join(
) -> Result<(), Box<dyn std::error::Error>> {
    let budget = {
        let root = ByteBudget::control_bytes().expect("test root layout");
        ByteBudget::try_new(root.checked_add(1024 * 1024).expect("test quota total"))
            .expect("test budget admission")
    };
    let observer = Arc::new(Owner {
        budget: budget.clone(),
        allowed: AtomicBool::new(true),
    });
    let tasks = Arc::new(Mutex::new(JoinSet::new()));
    let (started, starting) = tokio::sync::oneshot::channel();
    let (release, released) = std::sync::mpsc::sync_channel(0);
    let output = Output::new(NativeHost {
        observer: Arc::clone(&observer),
        tasks: Arc::clone(&tasks),
        gate: Mutex::new(Some(BlockingGate { started, released })),
    })?;
    let mut head = ResponseHead::new(StatusCode::OK);
    head.output_owner = Some(output);
    let mut encoder = Encoder::response(
        ContentEncoding::Gzip,
        &mut head,
        Bytes::from(vec![b'x'; 4096]),
    );
    let mut context = Context::from_waker(Waker::noop());
    assert!(Pin::new(&mut encoder).poll_next(&mut context).is_pending());
    tokio::time::timeout(std::time::Duration::from_secs(1), starting).await??;
    drop(encoder);
    drop(head);
    assert!(!observer.allowed.load(Ordering::Acquire));
    assert!(budget.used_bytes() > ByteBudget::control_bytes().expect("root layout"));
    let mut accepted = std::mem::take(&mut *tasks.lock().expect("native fixture registry"));
    let mut joined = Box::pin(accepted.join_next());
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(20), joined.as_mut())
            .await
            .is_err()
    );
    assert!(budget.used_bytes() > ByteBudget::control_bytes().expect("root layout"));
    release.send(())?;
    tokio::time::timeout(std::time::Duration::from_secs(1), joined.as_mut())
        .await?
        .ok_or("native task missing")??;
    drop(joined);
    assert!(accepted.is_empty());
    assert_eq!(
        budget.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    Ok(())
}

/// Refused native callback storage terminates the actual stream before any plain later chunk.
#[cfg(feature = "compress-gzip")]
#[tokio::test]
async fn managed_work_admission_refusal_cannot_become_plain_stream_success(
) -> Result<(), Box<dyn std::error::Error>> {
    let budget = {
        let root = ByteBudget::control_bytes().expect("test root layout");
        ByteBudget::try_new(root.checked_add(1024 * 1024).expect("test quota total"))
            .expect("test budget admission")
    };
    let observer = Arc::new(Owner {
        budget: budget.clone(),
        allowed: AtomicBool::new(true),
    });
    let tasks = Arc::new(Mutex::new(JoinSet::new()));
    let output = Output::new(NativeHost {
        observer,
        tasks: Arc::clone(&tasks),
        gate: Mutex::new(None),
    })?;
    let mut head = ResponseHead::new(StatusCode::OK);
    head.output_owner = Some(output);
    let stream = futures_util::stream::iter([
        Ok::<_, io::Error>(Bytes::from(vec![b'x'; 4096])),
        Ok(Bytes::from_static(b"never publish a later plain chunk")),
    ]);
    let mut encoder = Encoder::response(
        ContentEncoding::Gzip,
        &mut head,
        crate::body::BodyStream::new(stream),
    );
    assert_eq!(
        head.headers()
            .get(crate::header::CONTENT_ENCODING)
            .and_then(|value| value.to_str().ok()),
        Some("gzip"),
        "native state must be admitted before testing later callback refusal"
    );
    let occupied = budget
        .reserve(budget.limit() - budget.used_bytes())
        .ok_or_else(|| io::Error::from(io::ErrorKind::OutOfMemory))?;
    let mut context = Context::from_waker(Waker::noop());
    assert!(matches!(
        Pin::new(&mut encoder).poll_next(&mut context),
        Poll::Ready(Some(Err(EncoderError::Io(error)))) if error.kind() == io::ErrorKind::OutOfMemory
    ));
    assert!(matches!(
        Pin::new(&mut encoder).poll_next(&mut context),
        Poll::Ready(None)
    ));
    assert!(tasks.lock().expect("native fixture registry").is_empty());
    drop(occupied);
    drop(encoder);
    drop(head);
    assert_eq!(
        budget.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    Ok(())
}

#[derive(Debug)]
struct Observer(Arc<Owner>);
impl OutputOwner for Observer {
    fn spawn_blocking(
        &self,
        work: BlockingWork,
    ) -> io::Result<AdmittedFuture<'static, io::Result<()>>> {
        self.0.spawn_blocking(work)
    }
    fn cancel_output(&self) {
        self.0.cancel_output();
    }

    fn check_output(&self) -> io::Result<()> {
        self.0.check_output()
    }
    fn poll_output(&self, context: &mut Context<'_>) -> io::Result<()> {
        self.0.poll_output(context)
    }
    fn allocation_budget(&self) -> &ByteBudget {
        self.0.allocation_budget()
    }
}

#[derive(Debug)]
struct Owner {
    budget: ByteBudget,
    allowed: AtomicBool,
}
impl OutputOwner for Owner {
    fn spawn_blocking(
        &self,
        _work: BlockingWork,
    ) -> io::Result<AdmittedFuture<'static, io::Result<()>>> {
        Err(io::ErrorKind::Unsupported.into())
    }
    fn cancel_output(&self) {
        self.allowed.store(false, Ordering::Release);
    }

    fn check_output(&self) -> io::Result<()> {
        if self.allowed.load(Ordering::Acquire) {
            Ok(())
        } else {
            Err(io::ErrorKind::PermissionDenied.into())
        }
    }
    fn poll_output(&self, _: &mut Context<'_>) -> io::Result<()> {
        self.check_output()
    }
    fn allocation_budget(&self) -> &ByteBudget {
        &self.budget
    }
}

#[test]
fn managed_writer_initial_and_growth_refusal_preserve_original_backing_and_recover(
) -> io::Result<()> {
    let root82 = ByteBudget::control_bytes().expect("test root layout");
    let budget = ByteBudget::try_new(root82.checked_add(32768).expect("test quota total"))
        .expect("test budget admission");
    let owner = Arc::new(Owner {
        budget: budget.clone(),
        allowed: AtomicBool::new(true),
    });
    let output = Output::new(Observer(Arc::clone(&owner)))?;
    let occupied = budget
        .reserve(budget.limit() - budget.used_bytes())
        .ok_or(io::ErrorKind::OutOfMemory)?;
    assert!(
        matches!(Writer::new(Some(output), None), Err(error) if error.kind() == io::ErrorKind::OutOfMemory)
    );
    drop(occupied);
    let mut writer = Writer::new(
        Some(Output::new(Observer(Arc::clone(&owner))).expect("admitted fixture output")),
        None,
    )?;
    writer.write_all(&vec![3; 4096])?;
    let original = writer.backing.bytes.clone();
    let credit = budget.used_bytes();
    let occupied = budget
        .reserve(budget.limit() - credit)
        .ok_or(io::ErrorKind::OutOfMemory)?;
    assert!(
        matches!(writer.write_all(&vec![4; 8192]), Err(error) if error.kind() == io::ErrorKind::OutOfMemory)
    );
    assert_eq!(writer.backing.bytes, original);
    assert_eq!(writer.backing.bytes.capacity(), 8192);
    drop(occupied);
    writer.write_all(&vec![4; 8192])?;
    assert_eq!(writer.backing.bytes.len(), 12288);
    assert!(budget.used_bytes() > writer.backing.bytes.capacity() + root82);
    drop(writer);
    assert_eq!(budget.used_bytes(), root82);
    Ok(())
}

#[test]
fn managed_writer_output_aliases_keep_the_actual_backing_credit_after_writer_drop() -> io::Result<()>
{
    let root83 = ByteBudget::control_bytes().expect("test root layout");
    let budget = ByteBudget::try_new(root83.checked_add(65536).expect("test quota total"))
        .expect("test budget admission");
    let owner = Arc::new(Owner {
        budget: budget.clone(),
        allowed: AtomicBool::new(true),
    });
    let weak = Arc::downgrade(&owner);
    let mut writer = Writer::new(
        Some(Output::new(Observer(Arc::clone(&owner))).expect("admitted fixture output")),
        None,
    )?;
    writer.write_all(b"original encoded backing")?;
    let bytes = writer.take()?;
    let alias = bytes.clone();
    let retained = budget.used_bytes();
    assert!(retained >= 8192);
    drop(writer);
    drop(owner);
    drop(bytes);
    assert_eq!(budget.used_bytes(), retained);
    assert!(weak.upgrade().is_some());
    assert_eq!(&alias[..], b"original encoded backing");
    drop(alias);
    assert_eq!(budget.used_bytes(), root83);
    assert!(weak.upgrade().is_none());
    Ok(())
}

#[test]
fn managed_writer_checks_original_authority_before_write_or_alias_creation() -> io::Result<()> {
    let root84 = ByteBudget::control_bytes().expect("test root layout");
    let budget = ByteBudget::try_new(root84.checked_add(65536).expect("test quota total"))
        .expect("test budget admission");
    let owner = Arc::new(Owner {
        budget: budget.clone(),
        allowed: AtomicBool::new(true),
    });
    let mut writer = Writer::new(
        Some(Output::new(Observer(Arc::clone(&owner))).expect("admitted fixture output")),
        None,
    )?;
    writer.write_all(b"before revoke")?;
    owner.allowed.store(false, Ordering::Release);
    assert!(
        matches!(writer.write_all(b"after revoke"), Err(error) if error.kind() == io::ErrorKind::PermissionDenied)
    );
    assert!(matches!(writer.take(), Err(error) if error.kind() == io::ErrorKind::PermissionDenied));
    assert_eq!(&writer.backing.bytes, b"before revoke");
    drop(writer);
    assert_eq!(budget.used_bytes(), root84);
    Ok(())
}

/// Yielding decoded chunks cannot reset the original cumulative resource limit.
#[test]
fn decoded_writer_limit_survives_backing_transfers_and_refuses_before_growth() -> io::Result<()> {
    let root = ByteBudget::control_bytes()?;
    let budget = ByteBudget::try_new(root.checked_add(65536).ok_or(io::ErrorKind::OutOfMemory)?)?;
    let owner = Arc::new(Owner {
        budget: budget.clone(),
        allowed: AtomicBool::new(true),
    });
    let output = Output::new(Observer(Arc::clone(&owner)))?;
    let mut writer = Writer::new(Some(output), Some(8))?;
    writer.write_all(b"1234")?;
    let first = writer.take()?;
    writer.write_all(b"5678")?;
    let second = writer.take()?;
    let before = budget.used_bytes();
    assert!(
        matches!(writer.write_all(b"9"), Err(error) if error.kind() == io::ErrorKind::FileTooLarge)
    );
    assert_eq!(budget.used_bytes(), before);
    assert_eq!(&first[..], b"1234");
    assert_eq!(&second[..], b"5678");
    drop(writer);
    assert!(budget.used_bytes() > root);
    drop(first);
    drop(second);
    assert_eq!(budget.used_bytes(), root);
    Ok(())
}

/// Original-domain factory refusal recovers and decoded overflow keeps its native class.
#[cfg(feature = "compress-gzip")]
#[tokio::test]
async fn managed_decoder_factory_refusal_recovery_and_decoded_limit() -> io::Result<()> {
    let root = ByteBudget::control_bytes()?;
    let budget = ByteBudget::try_new(
        root.checked_add(super::GZIP_DECODER_DATA_BYTES + 128 * 1024)
            .ok_or(io::ErrorKind::OutOfMemory)?,
    )?;
    let observer = Arc::new(Owner {
        budget: budget.clone(),
        allowed: AtomicBool::new(true),
    });
    let output = Output::new(Observer(Arc::clone(&observer)))?;
    let mut headers = crate::header::HeaderMap::new();
    headers.insert(
        crate::header::CONTENT_ENCODING,
        crate::header::HeaderValue::from_static("gzip"),
    );
    let occupied = ng_gateway_runtime::allocation::Buffer::try_new(
        &budget,
        budget.limit() - budget.used_bytes(),
        |_| 0u8,
    )?;
    assert!(
        matches!(super::Decoder::with_owner(futures_util::stream::empty(), &headers, output.clone(), 8),
        Err(error) if error.kind() == io::ErrorKind::OutOfMemory)
    );
    drop(occupied);
    let mut fixture = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    fixture.write_all(b"original")?;
    let encoded = Bytes::from(fixture.finish()?);
    assert!(
        encoded.len() < 2049,
        "this original-domain backing fixture has no CPU executor"
    );
    let before = budget.used_bytes();
    let mut decoder = super::Decoder::with_owner(
        futures_util::stream::iter([Ok(encoded.clone())]),
        &headers,
        output.clone(),
        8,
    )?;
    let decoded = futures_util::StreamExt::next(&mut decoder)
        .await
        .ok_or(io::ErrorKind::UnexpectedEof)?
        .map_err(|_| io::ErrorKind::InvalidData)?;
    assert_eq!(&decoded[..], b"original");
    assert!(futures_util::StreamExt::next(&mut decoder).await.is_none());
    drop(decoder);
    assert!(budget.used_bytes() > before);
    drop(decoded);
    assert_eq!(budget.used_bytes(), before);
    let mut decoder = super::Decoder::with_owner(
        futures_util::stream::iter([
            Ok(encoded),
            Ok(Bytes::from_static(b"never expose an unprocessed tail")),
        ]),
        &headers,
        output.clone(),
        7,
    )?;
    assert!(matches!(
        futures_util::StreamExt::next(&mut decoder).await,
        Some(Err(crate::error::PayloadError::Overflow))
    ));
    assert!(futures_util::StreamExt::next(&mut decoder).await.is_none());
    drop(decoder);
    drop(output);
    assert_eq!(budget.used_bytes(), root);
    Ok(())
}

#[test]
fn native_encoder_constructor_quota_failure_never_becomes_identity_success() -> io::Result<()> {
    for encoding in [
        #[cfg(feature = "compress-gzip")]
        ContentEncoding::Deflate,
        #[cfg(feature = "compress-gzip")]
        ContentEncoding::Gzip,
        #[cfg(feature = "compress-brotli")]
        ContentEncoding::Brotli,
        #[cfg(feature = "compress-zstd")]
        ContentEncoding::Zstd,
    ] {
        let root85 = ByteBudget::control_bytes().expect("test root layout");
        let budget = ByteBudget::try_new(root85.checked_add(65536).expect("test quota total"))
            .expect("test budget admission");
        let owner = Arc::new(Owner {
            budget: budget.clone(),
            allowed: AtomicBool::new(true),
        });
        let output = Output::new(Observer(Arc::clone(&owner)))?;
        let occupied = budget
            .reserve(budget.limit() - budget.used_bytes())
            .ok_or(io::ErrorKind::OutOfMemory)?;
        let mut head = ResponseHead::new(StatusCode::OK);
        head.output_owner = Some(output);
        let encoder = Encoder::response(
            encoding,
            &mut head,
            Bytes::from_static(b"never publish a plain fallback"),
        );
        assert_eq!(encoder.size(), BodySize::Stream);
        let mut encoder = match encoder.try_into_bytes() {
            Err(encoder) => encoder,
            Ok(_) => return Err(io::Error::other("failed constructor became plain success")),
        };
        drop(occupied);
        let mut context = Context::from_waker(Waker::noop());
        assert!(
            matches!(Pin::new(&mut encoder).poll_next(&mut context), Poll::Ready(Some(Err(EncoderError::Io(error)))) if error.kind() == io::ErrorKind::OutOfMemory)
        );
        assert!(matches!(
            Pin::new(&mut encoder).poll_next(&mut context),
            Poll::Ready(None)
        ));
        drop(encoder);
        drop(head);
        assert_eq!(budget.used_bytes(), root85);
    }
    Ok(())
}

/// A producer error cannot be followed by plaintext or recovered through try_into_bytes.
#[cfg(feature = "compress-gzip")]
#[test]
fn ordinary_encoder_body_error_is_terminal_for_poll_and_bytes_conversion() -> io::Result<()> {
    let stream = futures_util::stream::iter([
        Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "first producer error",
        )),
        Ok(Bytes::from_static(
            b"never publish plaintext after encoding failed",
        )),
    ]);
    let mut head = ResponseHead::new(StatusCode::OK);
    let mut encoder = Encoder::response(
        ContentEncoding::Gzip,
        &mut head,
        crate::body::BodyStream::new(stream),
    );
    let mut context = Context::from_waker(Waker::noop());
    match Pin::new(&mut encoder).poll_next(&mut context) {
        Poll::Ready(Some(Err(EncoderError::Body(error)))) => {
            let error = error
                .downcast_ref::<io::Error>()
                .ok_or(io::ErrorKind::InvalidData)?;
            assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
            assert_eq!(error.to_string(), "first producer error");
        }
        _ => return Err(io::Error::other("producer error was not preserved")),
    }
    assert_eq!(encoder.size(), BodySize::Stream);
    assert!(matches!(
        Pin::new(&mut encoder).poll_next(&mut context),
        Poll::Ready(None)
    ));
    assert!(encoder.try_into_bytes().is_err());
    Ok(())
}

/// Inline parser failure consumes the coding state instead of exposing a later raw chunk.
#[cfg(feature = "compress-gzip")]
#[test]
fn ordinary_decoder_inline_error_is_terminal() {
    let stream = futures_util::stream::iter([
        Ok(Bytes::from_static(b"invalid-gzip-header")),
        Ok(Bytes::from_static(
            b"never expose compressed tail as plain bytes",
        )),
    ]);
    let mut decoder = super::Decoder::new(stream, ContentEncoding::Gzip);
    let mut context = Context::from_waker(Waker::noop());
    assert!(matches!(
        futures_core::Stream::poll_next(Pin::new(&mut decoder), &mut context),
        Poll::Ready(Some(Err(_)))
    ));
    assert!(matches!(
        futures_core::Stream::poll_next(Pin::new(&mut decoder), &mut context),
        Poll::Ready(None)
    ));
}

/// A completed native failure is observed once and its JoinHandle is never polled again.
#[cfg(feature = "compress-gzip")]
#[tokio::test]
async fn ordinary_decoder_blocking_error_is_terminal() -> io::Result<()> {
    let stream = futures_util::stream::iter([
        Ok(Bytes::from(vec![0; 4096])),
        Ok(Bytes::from_static(b"never expose native failure tail")),
    ]);
    let mut decoder = super::Decoder::new(stream, ContentEncoding::Gzip);
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        futures_util::StreamExt::next(&mut decoder),
    )
    .await
    .map_err(io::Error::other)?;
    assert!(matches!(result, Some(Err(_))));
    assert!(futures_util::StreamExt::next(&mut decoder).await.is_none());
    Ok(())
}

/// Taking the first decoded chunk does not reset the second chunk's cumulative limit.
#[cfg(feature = "compress-gzip")]
#[tokio::test]
async fn managed_decoder_two_chunks_keep_cumulative_limit_and_last_alias() -> io::Result<()> {
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    encoder.write_all(b"1234")?;
    encoder.flush()?;
    let split = encoder.get_ref().len();
    encoder.write_all(b"5678")?;
    let encoded = encoder.finish()?;
    assert!(split > 0 && split < encoded.len() && encoded.len() < 2049);
    for limit in [8, 7] {
        let root = ByteBudget::control_bytes()?;
        let budget = ByteBudget::try_new(root + super::GZIP_DECODER_DATA_BYTES + 128 * 1024)?;
        let observer = Arc::new(Owner {
            budget: budget.clone(),
            allowed: AtomicBool::new(true),
        });
        let output = Output::new(Observer(Arc::clone(&observer)))?;
        let baseline = budget.used_bytes();
        let mut headers = crate::header::HeaderMap::new();
        headers.insert(
            crate::header::CONTENT_ENCODING,
            crate::header::HeaderValue::from_static("gzip"),
        );
        let stream = futures_util::stream::iter([
            Ok(Bytes::copy_from_slice(&encoded[..split])),
            Ok(Bytes::copy_from_slice(&encoded[split..])),
        ]);
        let mut decoder = super::Decoder::with_owner(stream, &headers, output.clone(), limit)?;
        let first = futures_util::StreamExt::next(&mut decoder)
            .await
            .ok_or(io::ErrorKind::UnexpectedEof)?
            .map_err(|error| io::Error::other(error.to_string()))?;
        assert_eq!(&first[..], b"1234");
        let second = futures_util::StreamExt::next(&mut decoder)
            .await
            .ok_or(io::ErrorKind::UnexpectedEof)?;
        if limit == 8 {
            let second = second.map_err(|error| io::Error::other(error.to_string()))?;
            assert_eq!(&second[..], b"5678");
            assert!(futures_util::StreamExt::next(&mut decoder).await.is_none());
            drop(second);
        } else {
            assert!(matches!(second, Err(crate::error::PayloadError::Overflow)));
            assert!(futures_util::StreamExt::next(&mut decoder).await.is_none());
        }
        drop(decoder);
        assert!(budget.used_bytes() > baseline);
        drop(first);
        assert_eq!(budget.used_bytes(), baseline);
        drop(output);
        assert_eq!(budget.used_bytes(), root);
    }
    Ok(())
}

/// The source-bound reservation covers all legal parser fields until real codec destruction.
#[cfg(feature = "compress-gzip")]
#[test]
fn managed_gzip_maximum_header_fields_keep_payload_capacity_until_drop() -> io::Result<()> {
    let mut encoder = flate2::GzBuilder::new()
        .extra(vec![b'e'; 65535])
        .filename(vec![b'n'; 65535])
        .comment(vec![b'c'; 65535])
        .write(Vec::new(), flate2::Compression::fast());
    encoder.write_all(b"payload")?;
    let encoded = encoder.finish()?;
    let root = ByteBudget::control_bytes()?;
    let budget = ByteBudget::try_new(root + super::GZIP_DECODER_DATA_BYTES + 128 * 1024)?;
    let observer = Arc::new(Owner {
        budget: budget.clone(),
        allowed: AtomicBool::new(true),
    });
    let output = Output::new(Observer(Arc::clone(&observer)))?;
    let baseline = budget.used_bytes();
    let mut headers = crate::header::HeaderMap::new();
    headers.insert(
        crate::header::CONTENT_ENCODING,
        crate::header::HeaderValue::from_static("gzip"),
    );
    let chunks = encoded
        .chunks(1024)
        .map(|chunk| Ok(Bytes::copy_from_slice(chunk)))
        .collect::<Vec<_>>();
    let stream = futures_util::StreamExt::chain(
        futures_util::stream::iter(chunks),
        futures_util::stream::pending(),
    );
    let mut decoder = super::Decoder::with_owner(stream, &headers, output.clone(), 7)?;
    let mut context = Context::from_waker(Waker::noop());
    let decoded = match futures_core::Stream::poll_next(Pin::new(&mut decoder), &mut context) {
        Poll::Ready(Some(Ok(bytes))) => bytes,
        _ => {
            return Err(io::Error::other(
                "maximum legal gzip header did not decode its payload",
            ))
        }
    };
    assert_eq!(&decoded[..], b"payload");
    assert!(budget.used_bytes() >= baseline + super::GZIP_DECODER_DATA_BYTES);
    drop(decoder);
    assert!(budget.used_bytes() > baseline);
    assert!(budget.used_bytes() < baseline + super::GZIP_DECODER_DATA_BYTES);
    drop(decoded);
    assert_eq!(budget.used_bytes(), baseline);
    drop(output);
    assert_eq!(budget.used_bytes(), root);
    Ok(())
}

/// Preserve callback Overflow through fixture publication, then join every accepted task.
#[cfg(feature = "compress-gzip")]
#[tokio::test]
async fn managed_native_decoder_overflow_is_not_replaced_by_its_own_cancellation() -> io::Result<()>
{
    let mut state = 7_u32;
    let source = (0..4096)
        .map(|_| {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (state >> 24) as u8
        })
        .collect::<Vec<_>>();
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    encoder.write_all(&source)?;
    let encoded = encoder.finish()?;
    assert!(
        encoded.len() >= 2049,
        "fixture must enter the real blocking decoder path"
    );
    let root = ByteBudget::control_bytes()?;
    let budget = ByteBudget::try_new(root + 2 * 1024 * 1024)?;
    let observer = Arc::new(Owner {
        budget: budget.clone(),
        allowed: AtomicBool::new(true),
    });
    let tasks = Arc::new(Mutex::new(JoinSet::new()));
    let output = Output::new(NativeHost {
        observer: Arc::clone(&observer),
        tasks: Arc::clone(&tasks),
        gate: Mutex::new(None),
    })?;
    let mut headers = crate::header::HeaderMap::new();
    headers.insert(
        crate::header::CONTENT_ENCODING,
        crate::header::HeaderValue::from_static("gzip"),
    );
    let mut decoder = super::Decoder::with_owner(
        futures_util::stream::iter([Ok(Bytes::from(encoded))]),
        &headers,
        output.clone(),
        7,
    )?;
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        futures_util::StreamExt::next(&mut decoder),
    )
    .await
    .map_err(io::Error::other)?;
    assert!(matches!(
        result,
        Some(Err(crate::error::PayloadError::Overflow))
    ));
    assert!(!observer.allowed.load(Ordering::Acquire));
    assert!(futures_util::StreamExt::next(&mut decoder).await.is_none());
    let mut accepted = std::mem::take(&mut *tasks.lock().map_err(|_| io::ErrorKind::Other)?);
    while let Some(result) = accepted.join_next().await {
        result.map_err(io::Error::other)?;
    }
    drop(decoder);
    drop(output);
    assert_eq!(budget.used_bytes(), root);
    Ok(())
}
