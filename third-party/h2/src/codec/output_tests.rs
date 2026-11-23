//! Native backing, per-publication staging and actual transport-flush regressions.

use super::framed_write::FramedWrite;
use crate::frame::{Data, Frame, Headers, Pseudo, StreamId};
use crate::hpack::{self, Header};
use bytes::{BufMut, Bytes, BytesMut};
use http::{
    header::{HeaderMap, HeaderName, HeaderValue},
    StatusCode,
};
use ng_gateway_runtime::admission::{
    blocking::BlockingWork,
    future::AdmittedFuture,
    output::{Output, OutputOwner},
    ByteBudget,
};
use std::{
    io,
    pin::Pin,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    task::{Context, Poll, Waker},
};
use tokio::io::AsyncWrite;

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
#[derive(Debug)]
struct Transport {
    bytes: Vec<u8>,
    remaining: usize,
    flush_ready: bool,
}
impl AsyncWrite for Transport {
    fn poll_write(
        self: Pin<&mut Self>,
        _: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        if this.remaining == 0 {
            return Poll::Pending;
        }
        let count = bytes.len().min(this.remaining);
        this.bytes.extend_from_slice(&bytes[..count]);
        this.remaining -= count;
        Poll::Ready(Ok(count))
    }
    fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        if self.flush_ready {
            Poll::Ready(Ok(()))
        } else {
            Poll::Pending
        }
    }
    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.poll_flush(cx)
    }
}
fn owner(budget: &ByteBudget) -> Arc<Owner> {
    Arc::new(Owner {
        budget: budget.clone(),
        allowed: AtomicBool::new(true),
    })
}
fn frame(owner: &Arc<Owner>, stream: u32, size: usize) -> Frame<Bytes> {
    let mut frame = Data::new(StreamId::from(stream), Bytes::from(vec![b'x'; size]));
    let erased: Output = Output::new(Observer(Arc::clone(owner))).expect("admitted fixture output");
    frame.output_owner = Some(erased);
    frame.into()
}
fn writer(remaining: usize, flush_ready: bool) -> FramedWrite<Transport, Bytes> {
    FramedWrite::new(
        Transport {
            bytes: Vec::new(),
            remaining,
            flush_ready,
        },
        None,
    )
    .expect("ordinary codec fixture construction")
}
#[test]
fn copied_and_chained_output_keep_original_backing_credit_and_fence_partial_writes(
) -> io::Result<()> {
    for size in [128, 1154, 16 * 1024] {
        let root233 = ByteBudget::control_bytes().expect("test root layout");
        let budget =
            ByteBudget::try_new(root233.checked_add(256 * 1024).expect("test quota total"))
                .expect("test budget admission");
        let owner = owner(&budget);
        let mut writer = writer(64, true);
        writer
            .buffer(frame(&owner, 1, size))
            .map_err(io::Error::other)?;
        let mut cx = Context::from_waker(Waker::noop());
        assert!(writer.flush(&mut cx).is_pending());
        assert_eq!(writer.get_mut().bytes.len(), 64);
        assert!(budget.used_bytes() > root233);
        owner.allowed.store(false, Ordering::Release);
        writer.get_mut().remaining = usize::MAX;
        assert!(
            matches!(writer.flush(&mut cx), Poll::Ready(Err(error)) if error.kind() == io::ErrorKind::PermissionDenied)
        );
        assert_eq!(writer.get_mut().bytes.len(), 64);
        drop(writer);
        assert_eq!(budget.used_bytes(), root233);
    }
    Ok(())
}
#[test]
fn empty_codec_buffer_retains_credit_until_underlying_flush_and_fences_that_flush() -> io::Result<()>
{
    let root234 = ByteBudget::control_bytes().expect("test root layout");
    let budget = ByteBudget::try_new(root234.checked_add(256 * 1024).expect("test quota total"))
        .expect("test budget admission");
    let owner = owner(&budget);
    let mut writer = writer(usize::MAX, false);
    writer
        .buffer(frame(&owner, 1, 128))
        .map_err(io::Error::other)?;
    let mut cx = Context::from_waker(Waker::noop());
    assert!(writer.flush(&mut cx).is_pending());
    assert_eq!(writer.get_mut().bytes.len(), 137);
    assert!(budget.used_bytes() > root234);
    owner.allowed.store(false, Ordering::Release);
    writer.get_mut().flush_ready = true;
    assert!(
        matches!(writer.flush(&mut cx), Poll::Ready(Err(error)) if error.kind() == io::ErrorKind::PermissionDenied)
    );
    drop(writer);
    assert_eq!(budget.used_bytes(), root234);
    Ok(())
}
#[test]
fn different_publications_wait_for_actual_flush_before_adopting_the_next_backing() -> io::Result<()>
{
    let root235 = ByteBudget::control_bytes().expect("test root layout");
    let first = ByteBudget::try_new(root235.checked_add(256 * 1024).expect("test quota total"))
        .expect("test budget admission");
    let root236 = ByteBudget::control_bytes().expect("test root layout");
    let second = ByteBudget::try_new(root236.checked_add(256 * 1024).expect("test quota total"))
        .expect("test budget admission");
    let a = owner(&first);
    let b = owner(&second);
    let mut writer = writer(usize::MAX, false);
    writer.buffer(frame(&a, 1, 128)).map_err(io::Error::other)?;
    let mut cx = Context::from_waker(Waker::noop());
    assert!(matches!(writer.poll_ready(&mut cx), Poll::Ready(Ok(()))));
    let pending = frame(&b, 3, 128);
    let pending_metadata = second.used_bytes();
    writer.buffer(pending).map_err(io::Error::other)?;
    assert!(writer.poll_ready(&mut cx).is_pending());
    assert!(first.used_bytes() > root236);
    assert_eq!(second.used_bytes(), pending_metadata);
    assert_eq!(writer.get_mut().bytes.len(), 137);
    writer.get_mut().flush_ready = true;
    assert!(matches!(writer.flush(&mut cx), Poll::Ready(Ok(()))));
    assert_eq!(writer.get_mut().bytes.len(), 274);
    drop(writer.take_last_data_frame());
    assert_eq!(first.used_bytes(), root236);
    assert_eq!(second.used_bytes(), root236);
    Ok(())
}

#[test]
fn connection_control_flush_cannot_lend_its_backing_to_an_exhausted_publication() -> io::Result<()>
{
    let root = ByteBudget::control_bytes()?;
    let connection = ByteBudget::try_new(root + 256 * 1024)?;
    let response = ByteBudget::try_new(root + 256 * 1024)?;
    let producer = owner(&response);
    let mut writer = FramedWrite::new(
        Transport {
            bytes: Vec::new(),
            remaining: usize::MAX,
            flush_ready: false,
        },
        Some(&connection),
    )?;
    writer
        .buffer(Frame::Settings(crate::frame::Settings::default()))
        .map_err(io::Error::other)?;
    let mut cx = Context::from_waker(Waker::noop());
    assert!(writer.flush(&mut cx).is_pending());
    let control_bytes = writer.get_mut().bytes.len();
    assert!(control_bytes > 0);
    assert!(connection.used_bytes() > root);

    let pending = frame(&producer, 1, 128);
    let occupied = response
        .reserve(response.limit() - response.used_bytes())
        .ok_or(io::ErrorKind::OutOfMemory)?;
    assert!(matches!(writer.poll_ready(&mut cx), Poll::Ready(Ok(()))));
    writer.buffer(pending).map_err(io::Error::other)?;
    assert!(writer.poll_ready(&mut cx).is_pending());
    assert_eq!(writer.get_mut().bytes.len(), control_bytes);
    writer.get_mut().flush_ready = true;
    assert!(matches!(writer.flush(&mut cx), Poll::Ready(Err(error))
        if error.kind() == io::ErrorKind::OutOfMemory));
    assert_eq!(writer.get_mut().bytes.len(), control_bytes);
    drop(writer);
    drop(occupied);
    assert_eq!(connection.used_bytes(), root);
    assert_eq!(response.used_bytes(), root);

    let mut recovered = FramedWrite::new(
        Transport {
            bytes: Vec::new(),
            remaining: usize::MAX,
            flush_ready: true,
        },
        Some(&connection),
    )?;
    recovered
        .buffer(frame(&producer, 3, 128))
        .map_err(io::Error::other)?;
    assert!(matches!(recovered.flush(&mut cx), Poll::Ready(Ok(()))));
    assert_eq!(recovered.get_mut().bytes.len(), 137);
    drop(recovered.take_last_data_frame());
    drop(recovered);
    assert_eq!(connection.used_bytes(), root);
    assert_eq!(response.used_bytes(), root);
    Ok(())
}

#[test]
fn later_control_frames_use_the_connection_domain_after_a_different_publication() -> io::Result<()>
{
    let root = ByteBudget::control_bytes()?;
    let connection = ByteBudget::try_new(root + 256 * 1024)?;
    let response = ByteBudget::try_new(root + 256 * 1024)?;
    let producer = owner(&response);
    let mut writer = FramedWrite::new(
        Transport {
            bytes: Vec::new(),
            remaining: usize::MAX,
            flush_ready: true,
        },
        Some(&connection),
    )?;
    writer
        .buffer(frame(&producer, 1, 128))
        .map_err(io::Error::other)?;
    let mut cx = Context::from_waker(Waker::noop());
    assert!(matches!(writer.flush(&mut cx), Poll::Ready(Ok(()))));
    drop(writer.take_last_data_frame());
    let response_bytes = writer.get_mut().bytes.len();
    assert_eq!(response.used_bytes(), root);
    let occupied = response
        .reserve(response.limit() - response.used_bytes())
        .ok_or(io::ErrorKind::OutOfMemory)?;

    writer.get_mut().flush_ready = false;
    writer
        .buffer(Frame::Settings(crate::frame::Settings::default()))
        .map_err(io::Error::other)?;
    assert!(writer.flush(&mut cx).is_pending());
    assert!(writer.get_mut().bytes.len() > response_bytes);
    assert!(connection.used_bytes() > root);
    assert_eq!(response.used_bytes(), response.limit());
    writer.get_mut().flush_ready = true;
    assert!(matches!(writer.flush(&mut cx), Poll::Ready(Ok(()))));
    assert_eq!(connection.used_bytes(), root);
    drop(occupied);
    drop(writer);
    assert_eq!(response.used_bytes(), root);
    Ok(())
}

#[test]
fn native_allocation_refusal_writes_nothing_and_recovers_in_the_same_original_domain(
) -> io::Result<()> {
    let root237 = ByteBudget::control_bytes().expect("test root layout");
    let budget = ByteBudget::try_new(root237.checked_add(256 * 1024).expect("test quota total"))
        .expect("test budget admission");
    let owner = owner(&budget);
    let pending = frame(&owner, 1, 128);
    let occupied = budget
        .reserve(budget.limit() - budget.used_bytes())
        .ok_or(io::ErrorKind::OutOfMemory)?;
    let mut blocked = writer(usize::MAX, true);
    blocked.buffer(pending).map_err(io::Error::other)?;
    let mut cx = Context::from_waker(Waker::noop());
    assert!(
        matches!(blocked.poll_ready(&mut cx), Poll::Ready(Err(error)) if error.kind() == io::ErrorKind::OutOfMemory)
    );
    assert!(blocked.get_mut().bytes.is_empty());
    drop(blocked);
    drop(occupied);
    let mut recovered = writer(usize::MAX, true);
    recovered
        .buffer(frame(&owner, 3, 128))
        .map_err(io::Error::other)?;
    assert!(matches!(recovered.flush(&mut cx), Poll::Ready(Ok(()))));
    assert_eq!(recovered.get_mut().bytes.len(), 137);
    drop(recovered.take_last_data_frame());
    assert_eq!(budget.used_bytes(), root237);
    Ok(())
}

fn managed_headers(owner: &Arc<Owner>, size: usize) -> io::Result<Headers> {
    let mut fields = HeaderMap::new();
    fields
        .try_insert(
            HeaderName::from_static("x-original-fact"),
            HeaderValue::from_bytes(&vec![0xff; size]).map_err(io::Error::other)?,
        )
        .map_err(io::Error::other)?;
    let mut headers = Headers::new(StreamId::from(1), Pseudo::response(StatusCode::OK), fields);
    headers.output_owner =
        Some(Output::new(Observer(Arc::clone(owner))).expect("admitted fixture output"));
    Ok(headers)
}

#[test]
fn managed_hpack_complete_temporary_keeps_credit_through_every_continuation() -> io::Result<()> {
    let root238 = ByteBudget::control_bytes().expect("test root layout");
    let budget = ByteBudget::try_new(root238.checked_add(1024 * 1024).expect("test quota total"))
        .expect("test budget admission");
    let owner = owner(&budget);
    let mut encoder = hpack::Encoder::default();
    let mut destination = BytesMut::new();
    let mut continuation =
        managed_headers(&owner, 4097)?.encode(&mut encoder, &mut (&mut destination).limit(64))?;
    assert!(continuation.is_some());
    let original = budget.used_bytes();
    assert!(original >= 4 * 4097);
    let mut fragments = 0;
    while let Some(frame) = continuation {
        assert_eq!(budget.used_bytes(), original);
        destination.clear();
        continuation = frame.encode(&mut (&mut destination).limit(64));
        fragments += 1;
    }
    assert!(fragments > 100);
    assert_eq!(budget.used_bytes(), root238);
    Ok(())
}

#[test]
fn managed_hpack_temporary_refuses_before_encoding_and_recovers_in_original_domain(
) -> io::Result<()> {
    let root239 = ByteBudget::control_bytes().expect("test root layout");
    let budget = ByteBudget::try_new(root239.checked_add(1024 * 1024).expect("test quota total"))
        .expect("test budget admission");
    let owner = owner(&budget);
    let pending = managed_headers(&owner, 4097)?;
    let occupied = budget
        .reserve(budget.limit() - budget.used_bytes())
        .ok_or(io::ErrorKind::OutOfMemory)?;
    let mut encoder = hpack::Encoder::default();
    let mut destination = BytesMut::new();
    assert!(
        matches!(pending.encode(&mut encoder, &mut (&mut destination).limit(64)), Err(error) if error.kind() == io::ErrorKind::OutOfMemory)
    );
    assert!(destination.is_empty());
    drop(occupied);
    let continuation =
        managed_headers(&owner, 4097)?.encode(&mut encoder, &mut (&mut destination).limit(64))?;
    assert!(budget.used_bytes() > root239);
    drop(continuation);
    assert_eq!(budget.used_bytes(), root239);
    Ok(())
}

#[test]
fn managed_hpack_cache_retains_bytes_without_retaining_completed_output_owner() -> io::Result<()> {
    let root240 = ByteBudget::control_bytes().expect("test root layout");
    let budget = ByteBudget::try_new(root240.checked_add(1024 * 1024).expect("test quota total"))
        .expect("test budget admission");
    let owner = owner(&budget);
    let weak = Arc::downgrade(&owner);
    let mut encoder = hpack::Encoder::default();
    let mut destination = BytesMut::new();
    assert!(managed_headers(&owner, 128)?
        .encode(&mut encoder, &mut (&mut destination).limit(4096))?
        .is_none());
    assert!(budget.used_bytes() > root240);
    drop(owner);
    assert!(weak.upgrade().is_none());
    let retained = budget.used_bytes();
    encoder.update_max_size(0);
    encoder.encode(
        Vec::<Header<Option<HeaderName>>>::new(),
        &mut destination,
        None,
    )?;
    assert!(budget.used_bytes() < retained);
    assert!(
        budget.used_bytes() > root240,
        "empty resident arrays still require their actual credit"
    );
    drop(encoder);
    assert_eq!(budget.used_bytes(), root240);
    Ok(())
}

fn literal(index: usize) -> Header<Option<HeaderName>> {
    Header::Field {
        name: Some(HeaderName::from_static("x-cache-original")),
        value: format!("entry-{index}")
            .parse::<HeaderValue>()
            .expect("ASCII fixture value"),
    }
}

#[test]
fn managed_hpack_cache_growth_failure_preserves_old_domain_and_recovers_with_new_domain(
) -> io::Result<()> {
    let root241 = ByteBudget::control_bytes().expect("test root layout");
    let first = ByteBudget::try_new(root241.checked_add(1024 * 1024).expect("test quota total"))
        .expect("test budget admission");
    let root242 = ByteBudget::control_bytes().expect("test root layout");
    let second = ByteBudget::try_new(root242.checked_add(1024 * 1024).expect("test quota total"))
        .expect("test budget admission");
    let mut encoder = hpack::Encoder::default();
    let mut destination = BytesMut::new();
    for index in 0..6 {
        encoder.encode([literal(index)], &mut destination, Some(&first))?;
    }
    let old = first.used_bytes();
    assert!(old > root242);
    let occupied = second
        .reserve(second.limit() - second.used_bytes())
        .ok_or(io::ErrorKind::OutOfMemory)?;
    destination.clear();
    assert!(
        matches!(encoder.encode([literal(6)], &mut destination, Some(&second)), Err(error) if error.kind() == io::ErrorKind::OutOfMemory)
    );
    assert!(destination.is_empty());
    assert_eq!(first.used_bytes(), old);
    drop(occupied);
    encoder.encode([literal(6)], &mut destination, Some(&second))?;
    assert!(first.used_bytes() > root242);
    assert!(second.used_bytes() > root242);
    drop(encoder);
    assert_eq!(first.used_bytes(), root242);
    assert_eq!(second.used_bytes(), root242);
    Ok(())
}

#[test]
fn later_ordinary_hpack_frames_grow_the_existing_admitted_connection_workspace() -> io::Result<()> {
    let root243 = ByteBudget::control_bytes().expect("test root layout");
    let budget = ByteBudget::try_new(root243.checked_add(1024 * 1024).expect("test quota total"))
        .expect("test budget admission");
    let mut encoder = hpack::Encoder::default();
    let mut destination = BytesMut::new();
    encoder.encode([literal(0)], &mut destination, Some(&budget))?;
    let initial = budget.used_bytes();
    for index in 1..40 {
        encoder.encode([literal(index)], &mut destination, None)?;
    }
    assert!(budget.used_bytes() > initial);
    drop(encoder);
    assert_eq!(budget.used_bytes(), root243);
    Ok(())
}

#[test]
fn ordinary_header_temporary_after_managed_response_keeps_original_connection_credit(
) -> io::Result<()> {
    let root244 = ByteBudget::control_bytes().expect("test root layout");
    let budget = ByteBudget::try_new(root244.checked_add(1024 * 1024).expect("test quota total"))
        .expect("test budget admission");
    let owner = owner(&budget);
    let mut encoder = hpack::Encoder::default();
    let mut destination = BytesMut::new();
    assert!(managed_headers(&owner, 128)?
        .encode(&mut encoder, &mut (&mut destination).limit(4096))?
        .is_none());
    let resident = budget.used_bytes();
    let mut ordinary = managed_headers(&owner, 4097)?;
    ordinary.output_owner.take();
    destination.clear();
    let continuation = ordinary.encode(&mut encoder, &mut (&mut destination).limit(64))?;
    let during = budget.used_bytes();
    println!("HPACK_ORDINARY_AFTER_MANAGED {{\"resident\":{resident},\"while_temporary_alive\":{during}}}");
    drop(continuation);
    drop(encoder);
    assert_eq!(budget.used_bytes(), root244);
    assert!(
        during >= resident + 4 * 4097,
        "ordinary continuation escaped the already-admitted connection domain"
    );
    Ok(())
}
