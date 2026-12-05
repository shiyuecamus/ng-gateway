//! Real multipart parsing and original Web ownership for the branding upload helper.
//!
//! Include as a child test module of `api::boot::branding`. These tests do not
//! certify route/RBAC wiring, database parameter ownership, or native SQL completion.

use super::{read_single_file_multipart, AssetKind, Upload, MAX_FAVICON_BYTES};
use crate::{
    ingress::{
        owner::{Origin, Owner},
        RequestArrival,
    },
    response::{error::WebError, WebResult},
};
use actix_multipart::Multipart;
use actix_web::{
    error::PayloadError,
    http::{
        header::{self, HeaderMap, HeaderValue},
        StatusCode,
    },
    rt::{System, SystemRunner},
    ResponseError,
};
use bytes::Bytes;
use futures_util::{
    stream,
    task::{waker_ref, ArcWake},
};
use mpsc::Sender;
use ng_gateway_domain::web::input::RequestInput;
use ng_gateway_runtime::{
    admission::{ByteBudget, ByteLease},
    allocation::{Buffer, Shared},
    cancellation::Authority,
    execution::{RuntimeContext, RuntimeOwner},
};
use std::{
    error::Error as StdError,
    future::Future,
    io::{Error as IoError, ErrorKind as StdErrorKind, Result as StdResult},
    pin::Pin,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc,
    },
    task::{Context, Poll},
    time::{Duration, Instant},
};
use tokio::{
    runtime::{Builder, Runtime},
    sync::{mpsc, oneshot},
    time,
};
use tokio_stream::wrappers::ReceiverStream;

type TestResult<T = ()> = Result<T, Box<dyn StdError>>;
type WireSender = Sender<Result<Bytes, PayloadError>>;

const BOUNDARY: &str = "branding-owner-fixture";

tokio::task_local! {
    static TEST_EXECUTION: RuntimeContext;
}

struct OwnedSystem {
    runtime: SystemRunner,
    execution: RuntimeContext,
}

impl OwnedSystem {
    fn new() -> Self {
        let original =
            ByteBudget::try_new(64 * 1024 * 1024).expect("branding upload process domain");
        let (runtime, execution): (Runtime, RuntimeContext) =
            RuntimeOwner::build(Builder::new_current_thread().enable_all(), original)
                .expect("branding upload runtime owner")
                .into();
        Self {
            runtime: System::with_tokio_rt(move || runtime),
            execution,
        }
    }

    fn block_on<F: Future>(&self, future: F) -> F::Output {
        self.runtime
            .block_on(TEST_EXECUTION.scope(self.execution.clone(), future))
    }
}

/// Use the same constructors as capture_arrival, retaining the real origin and business view.
struct Intake {
    owner: Shared<Owner>,
    arrival: RequestArrival,
}

impl Intake {
    fn new(received_at: Instant) -> StdResult<Self> {
        let owner = TEST_EXECUTION.with(|execution| {
            let process =
                Authority::new(execution.allocation_budget().clone()).map_err(IoError::other)?;
            Owner::new(execution.clone(), process.into(), 8, 2)
        })?;
        let origin = Owner::arrive(&owner, received_at)?;
        let business = Origin::business(&origin)?;
        Ok(Self {
            owner,
            arrival: RequestArrival {
                received_at,
                origin,
                business,
            },
        })
    }

    async fn shutdown(self) -> StdResult<()> {
        let Self { owner, arrival } = self;
        drop(arrival);
        owner.stop().await
    }
}

#[derive(Default)]
struct WakeCount(AtomicUsize);

impl ArcWake for WakeCount {
    fn wake_by_ref(this: &Arc<Self>) {
        this.0.fetch_add(1, Ordering::AcqRel);
    }
}

fn poll_once<F: Future>(future: Pin<&mut F>, wakes: &Arc<WakeCount>) -> Poll<F::Output> {
    let waker = waker_ref(wakes);
    future.poll(&mut Context::from_waker(&waker))
}

fn headers() -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("multipart/form-data; boundary=branding-owner-fixture"),
    );
    headers
}

/// No filename is supplied: the original helper accepts the first named form field.
fn field_header(mime: Option<&str>, length: Option<usize>) -> Vec<u8> {
    let mut header =
        format!("--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"arbitrary\"\r\n");
    if let Some(mime) = mime {
        header.push_str(&format!("Content-Type: {mime}\r\n"));
    }
    if let Some(length) = length {
        header.push_str(&format!("Content-Length: {length}\r\n"));
    }
    header.push_str("\r\n");
    header.into_bytes()
}

fn wire(parts: &[(Option<&str>, &[u8])]) -> Vec<u8> {
    let mut bytes = Vec::new();
    for (mime, data) in parts {
        bytes.extend_from_slice(&field_header(*mime, None));
        bytes.extend_from_slice(data);
        bytes.extend_from_slice(b"\r\n");
    }
    bytes.extend_from_slice(format!("--{BOUNDARY}--\r\n").as_bytes());
    bytes
}

fn multipart(bytes: &[u8], chunk_size: usize) -> Multipart {
    let chunks = bytes
        .chunks(chunk_size)
        .map(|chunk| Ok::<_, PayloadError>(Bytes::copy_from_slice(chunk)))
        .collect::<Vec<_>>();
    Multipart::new(&headers(), stream::iter(chunks))
}

fn pending_multipart() -> (WireSender, Multipart) {
    let (sender, receiver) = mpsc::channel(4);
    (
        sender,
        Multipart::new(&headers(), ReceiverStream::new(receiver)),
    )
}

fn send(sender: &WireSender, bytes: impl Into<Bytes>) -> StdResult<()> {
    sender
        .try_send(Ok(bytes.into()))
        .map_err(|_| IoError::other("multipart fixture channel unavailable"))
}

fn error(result: WebResult<RequestInput<Upload>>) -> TestResult<WebError> {
    match result {
        Err(error) => Ok(error),
        Ok(input) => {
            drop(input);
            Err(IoError::other("upload unexpectedly accepted").into())
        }
    }
}

fn ready_error(result: Poll<WebResult<RequestInput<Upload>>>) -> TestResult<WebError> {
    match result {
        Poll::Ready(result) => error(result),
        Poll::Pending => Err(IoError::other("upload did not retire after rejection").into()),
    }
}

/// Contenders retain real bytes in the same domain, with no private-cell-size assumption.
fn occupy_except(original: &ByteBudget, remaining: usize) -> StdResult<Buffer<u8>> {
    let length = original
        .limit()
        .checked_sub(original.used_bytes())
        .and_then(|free| free.checked_sub(remaining))
        .ok_or(StdErrorKind::InvalidInput)?;
    Buffer::try_new(original, length, |_| 0)
}

#[actix_web::rt::test(system = "OwnedSystem")]
async fn branding_upload_allowed_mimes_and_first_field_preserve_original_contract() -> TestResult {
    for (kind, mime) in [
        (AssetKind::Logo, "image/png"),
        (AssetKind::Logo, "image/webp"),
        (AssetKind::Logo, "image/jpeg"),
        (AssetKind::Favicon, "image/x-icon"),
        (AssetKind::Favicon, "image/vnd.microsoft.icon"),
        (AssetKind::Favicon, "image/png"),
    ] {
        let intake = Intake::new(Instant::now())?;
        let original = intake.owner.allocation_budget().clone();
        let baseline = original.used_bytes();
        let bytes = wire(&[
            (Some(mime), b"first"),
            (Some("text/plain"), b"ignored second field"),
        ]);
        let mut body = multipart(&bytes, 7);
        let input = read_single_file_multipart(&mut body, 16, kind, &intake.arrival).await?;
        assert_eq!(input.mime, mime);
        assert_eq!(input.bytes, b"first");
        assert!(input.storage_credit().is_admitted_by(&original));
        assert_eq!(
            input.storage_credit().bytes(),
            input.mime.capacity() + input.bytes.capacity()
        );
        assert!(original.used_bytes() >= baseline + input.storage_credit().bytes());
        drop(input);
        drop(body);
        assert_eq!(original.used_bytes(), baseline);
        intake.shutdown().await?;
    }
    Ok(())
}

#[actix_web::rt::test(system = "OwnedSystem")]
async fn branding_upload_limits_empty_missing_mime_and_parser_errors_keep_source_errors(
) -> TestResult {
    let intake = Intake::new(Instant::now())?;
    let original = intake.owner.allocation_budget().clone();
    let baseline = original.used_bytes();
    for (limit, chunk_size) in [(16, 5), (MAX_FAVICON_BYTES, 8191)] {
        let exact = vec![0x51; limit];
        let bytes = wire(&[(Some("image/png"), &exact)]);
        let mut body = multipart(&bytes, chunk_size);
        let input =
            read_single_file_multipart(&mut body, limit, AssetKind::Favicon, &intake.arrival)
                .await?;
        assert_eq!(input.bytes, exact);
        drop(input);
        drop(body);
        assert_eq!(original.used_bytes(), baseline);

        let over = vec![0x51; limit + 1];
        let bytes = wire(&[(Some("image/png"), &over)]);
        let mut body = multipart(&bytes, chunk_size);
        let failure = error(
            read_single_file_multipart(&mut body, limit, AssetKind::Favicon, &intake.arrival).await,
        )?;
        assert_eq!(failure.status_code(), StatusCode::BAD_REQUEST);
        assert!(matches!(failure, WebError::BadRequest(message)
            if message == format!("File too large: {} bytes (max {})", limit + 1, limit)));
        drop(body);
        assert_eq!(original.used_bytes(), baseline);
    }

    for (parts, expected) in [
        (vec![], "No file uploaded"),
        (vec![(Some("image/png"), b"".as_slice())], "Empty file uploaded"),
        (vec![(None, b"x".as_slice())], "Invalid content-type: `<empty>` (allowed: [\"image/png\", \"image/webp\", \"image/jpeg\"])"),
        (vec![(Some("image/png; charset=utf-8"), b"x".as_slice())], "Invalid content-type: `image/png; charset=utf-8` (allowed: [\"image/png\", \"image/webp\", \"image/jpeg\"])"),
    ] {
        let mut body = multipart(&wire(&parts), 11);
        let failure = error(read_single_file_multipart(&mut body, 16, AssetKind::Logo, &intake.arrival).await)?;
        assert_eq!(failure.status_code(), StatusCode::BAD_REQUEST);
        assert!(matches!(failure, WebError::BadRequest(message) if message == expected));
        drop(body);
        assert_eq!(original.used_bytes(), baseline);
    }

    let mut malformed_headers = HeaderMap::new();
    malformed_headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("multipart/form-data"),
    );
    let mut malformed = Multipart::new(
        &malformed_headers,
        stream::empty::<Result<Bytes, PayloadError>>(),
    );
    let failure = error(
        read_single_file_multipart(&mut malformed, 16, AssetKind::Logo, &intake.arrival).await,
    )?;
    // Branding historically converts MultipartError into this WebError variant/status.
    assert_eq!(failure.status_code(), StatusCode::INTERNAL_SERVER_ERROR);
    assert!(
        matches!(failure, WebError::MultipartError(message) if message == "Multipart boundary is not found")
    );
    drop(malformed);
    assert_eq!(original.used_bytes(), baseline);

    let mut truncated = field_header(Some("image/png"), None);
    truncated.extend_from_slice(b"unterminated");
    let mut malformed = multipart(&truncated, 7);
    let failure = error(
        read_single_file_multipart(&mut malformed, 16, AssetKind::Logo, &intake.arrival).await,
    )?;
    assert_eq!(failure.status_code(), StatusCode::INTERNAL_SERVER_ERROR);
    assert!(matches!(failure, WebError::MultipartError(message)
        if message == "Multipart stream is incomplete"));
    drop(malformed);
    assert_eq!(original.used_bytes(), baseline);
    intake.shutdown().await?;
    Ok(())
}

#[actix_web::rt::test(system = "OwnedSystem")]
async fn branding_upload_mime_and_real_growth_refuse_then_recover_same_domain() -> TestResult {
    let intake = Intake::new(Instant::now())?;
    let original = intake.owner.allocation_budget().clone();
    let baseline = original.used_bytes();
    let wakes = Arc::new(WakeCount::default());
    let (sender, mut body) = pending_multipart();
    let mut read = Box::pin(read_single_file_multipart(
        &mut body,
        16,
        AssetKind::Logo,
        &intake.arrival,
    ));
    assert!(poll_once(read.as_mut(), &wakes).is_pending());

    // Measure the real canonical receipt allocation, not the old Tokio private task layout.
    let after_reader = original.used_bytes();
    let receipt = RequestInput::new(intake.arrival.business.clone(), || {
        Ok((String::new(), ByteLease::new(original.clone())))
    })?;
    let receipt_bytes = original.used_bytes() - after_reader;
    drop(receipt);
    assert_eq!(original.used_bytes(), after_reader);
    let pressure = occupy_except(&original, receipt_bytes + "image/png".len() - 1)?;
    send(&sender, wire(&[(Some("image/png"), b"x")]))?;
    let failure = ready_error(poll_once(read.as_mut(), &wakes))?;
    assert!(matches!(failure, WebError::TooManyRequests));
    drop(read);
    drop(body);
    drop(sender);
    drop(pressure);
    assert_eq!(original.used_bytes(), baseline);

    let (sender, mut body) = pending_multipart();
    let mut read = Box::pin(read_single_file_multipart(
        &mut body,
        8192,
        AssetKind::Logo,
        &intake.arrival,
    ));
    assert!(poll_once(read.as_mut(), &wakes).is_pending());
    send(&sender, field_header(Some("image/png"), Some(6144)))?;
    assert!(poll_once(read.as_mut(), &wakes).is_pending());
    let before_backing = original.used_bytes();
    send(&sender, vec![0x61; 4096])?;
    assert!(poll_once(read.as_mut(), &wakes).is_pending());
    assert_eq!(original.used_bytes(), before_backing + 4096);
    let pressure = occupy_except(&original, 8191)?;
    send(&sender, vec![0x62; 2048])?;
    let failure = ready_error(poll_once(read.as_mut(), &wakes))?;
    assert!(matches!(failure, WebError::TooManyRequests));
    drop(read);
    drop(body);
    drop(sender);
    drop(pressure);
    assert_eq!(original.used_bytes(), baseline);

    let expected = vec![0x63; 6144];
    let mut body = multipart(&wire(&[(Some("image/png"), &expected)]), 2048);
    let input =
        read_single_file_multipart(&mut body, 8192, AssetKind::Logo, &intake.arrival).await?;
    assert_eq!(input.bytes, expected);
    assert_eq!(
        input.storage_credit().bytes(),
        input.mime.capacity() + input.bytes.capacity()
    );
    assert!(input.storage_credit().is_admitted_by(&original));
    drop(input);
    drop(body);
    assert_eq!(original.used_bytes(), baseline);
    intake.shutdown().await?;
    Ok(())
}

#[actix_web::rt::test(system = "OwnedSystem")]
async fn branding_upload_pending_first_field_and_body_are_woken_by_actual_web_stop() -> TestResult {
    for midway in [false, true] {
        let intake = Intake::new(Instant::now())?;
        let original = intake.owner.allocation_budget().clone();
        let baseline = original.used_bytes();
        let wakes = Arc::new(WakeCount::default());
        let (sender, mut body) = pending_multipart();
        let mut read = Box::pin(read_single_file_multipart(
            &mut body,
            512,
            AssetKind::Logo,
            &intake.arrival,
        ));
        assert!(poll_once(read.as_mut(), &wakes).is_pending());
        if midway {
            send(&sender, field_header(Some("image/png"), Some(512)))?;
            assert!(poll_once(read.as_mut(), &wakes).is_pending());
            let before_backing = original.used_bytes();
            send(&sender, vec![0x64; 128])?;
            assert!(poll_once(read.as_mut(), &wakes).is_pending());
            assert_eq!(original.used_bytes(), before_backing + 512);
        }
        let before_stop = wakes.0.load(Ordering::Acquire);
        intake.owner.begin_stop();
        assert!(wakes.0.load(Ordering::Acquire) > before_stop);
        let failure = ready_error(poll_once(read.as_mut(), &wakes))?;
        assert!(matches!(failure, WebError::ServiceUnavailable));
        drop(read);
        drop(body);
        drop(sender);
        assert_eq!(original.used_bytes(), baseline);
        intake.shutdown().await?;
    }
    Ok(())
}

#[actix_web::rt::test(system = "OwnedSystem")]
async fn branding_upload_preserves_bound_input_deadline_and_invents_none_when_unbound() -> TestResult
{
    let received_at = Instant::now();
    let intake = Intake::new(received_at)?;
    intake
        .arrival
        .origin
        .bind_read_deadline(received_at + Duration::from_millis(250))?;
    let original = intake.owner.allocation_budget().clone();
    let baseline = original.used_bytes();
    let wakes = Arc::new(WakeCount::default());
    let (sender, mut body) = pending_multipart();
    let mut read = Box::pin(read_single_file_multipart(
        &mut body,
        16,
        AssetKind::Logo,
        &intake.arrival,
    ));
    assert!(poll_once(read.as_mut(), &wakes).is_pending());
    let before_expiry = wakes.0.load(Ordering::Acquire);
    // This timer belongs only to the fixture; the upload helper adds no timeout.
    time::sleep(Duration::from_millis(300)).await;
    assert!(wakes.0.load(Ordering::Acquire) > before_expiry);
    let failure = ready_error(poll_once(read.as_mut(), &wakes))?;
    assert!(matches!(failure, WebError::RequestTimeout));
    drop(read);
    drop(body);
    drop(sender);
    assert_eq!(original.used_bytes(), baseline);
    intake.shutdown().await?;

    let old_arrival = Instant::now()
        .checked_sub(Duration::from_secs(3600))
        .ok_or_else(|| IoError::other("fixture arrival underflow"))?;
    let intake = Intake::new(old_arrival)?;
    let (sender, mut body) = pending_multipart();
    let mut read = Box::pin(read_single_file_multipart(
        &mut body,
        16,
        AssetKind::Logo,
        &intake.arrival,
    ));
    assert!(poll_once(read.as_mut(), &wakes).is_pending());
    send(&sender, wire(&[(Some("image/png"), b"accepted")]))?;
    let input = read.await?;
    assert_eq!(input.bytes, b"accepted");
    drop(input);
    drop(body);
    drop(sender);
    intake.shutdown().await?;
    Ok(())
}

#[actix_web::rt::test(system = "OwnedSystem")]
async fn branding_upload_lost_http_waiter_keeps_received_data_until_real_work_finishes(
) -> TestResult {
    let intake = Intake::new(Instant::now())?;
    let original = intake.owner.allocation_budget().clone();
    let expected = vec![0x72; 4096];
    let mut body = multipart(&wire(&[(Some("image/png"), &expected)]), 513);
    let input =
        read_single_file_multipart(&mut body, 4096, AssetKind::Logo, &intake.arrival).await?;
    let admitted_bytes = input.storage_credit().bytes();
    drop(body);
    let finished = Arc::new(AtomicBool::new(false));
    let completed = Arc::clone(&finished);
    let (entered, entering) = oneshot::channel();
    let (release, releasing) = oneshot::channel::<()>();
    let arrival = intake.arrival.clone();
    let original_work = original.clone();
    let waiter = tokio::spawn(async move {
        arrival
            .run_input(input, move |upload, context| async move {
                assert!(context.storage_credit().is_admitted_by(&original_work));
                entered
                    .send(context.storage_credit().bytes())
                    .map_err(|_| WebError::ServiceUnavailable)?;
                releasing.await.map_err(|_| WebError::ServiceUnavailable)?;
                assert_eq!(upload.mime, "image/png");
                assert_eq!(upload.bytes.len(), 4096);
                assert!(upload.bytes.iter().all(|byte| *byte == 0x72));
                assert_eq!(context.storage_credit().bytes(), admitted_bytes);
                drop(upload);
                completed.store(true, Ordering::Release);
                Ok::<_, WebError>(4096_usize)
            })
            .await
    });
    assert_eq!(
        time::timeout(Duration::from_secs(2), entering).await??,
        admitted_bytes
    );
    waiter.abort();
    assert!(waiter.await.is_err_and(|error| error.is_cancelled()));
    assert!(!finished.load(Ordering::Acquire));
    assert!(original.used_bytes() >= ByteBudget::control_bytes()? + admitted_bytes);

    let Intake { owner, arrival } = intake;
    drop(arrival);
    let wakes = Arc::new(WakeCount::default());
    let mut stopped = Box::pin(owner.stop());
    assert!(poll_once(stopped.as_mut(), &wakes).is_pending());
    assert!(!finished.load(Ordering::Acquire));
    release
        .send(())
        .map_err(|_| IoError::other("accepted upload work vanished"))?;
    time::timeout(Duration::from_secs(2), stopped).await??;
    assert!(finished.load(Ordering::Acquire));
    drop(owner);
    assert_eq!(original.used_bytes(), ByteBudget::control_bytes()?);
    Ok(())
}
