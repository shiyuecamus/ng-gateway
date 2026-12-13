use super::*;
use crate::ffi::abi::{NgLogSink, NG_STATUS_SHUTDOWN_INCOMPLETE};
use mpsc::Sender;
use std::{
    error::Error as StdError,
    ffi::c_void,
    io::Error as IoError,
    ptr, slice,
    sync::{mpsc, Condvar},
    time::Duration,
};
use tokio::{task, time};

struct Destination {
    entered: Sender<()>,
    gate: Mutex<bool>,
    release: Condvar,
    raw: Mutex<Vec<u8>>,
}

unsafe extern "C" fn receive(context: *mut c_void, bytes: *const u8, len: u64) {
    // SAFETY: The test retains this destination and the caller exclusively lends the payload.
    let destination = unsafe { &*context.cast::<Destination>() };
    // SAFETY: The logging caller lends the validated byte range until this callback returns.
    let bytes = unsafe { slice::from_raw_parts(bytes, len as usize) };
    if let Ok(mut raw) = destination.raw.lock() {
        raw.extend_from_slice(bytes);
    }
    let _ = destination.entered.send(());
    if let Ok(gate) = destination.gate.lock() {
        let _retained =
            destination
                .release
                .wait_timeout_while(gate, Duration::from_secs(3), |open| !*open);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn admitted_capture_survives_stop_and_output_bytes_remain_charged_through_callback(
) -> Result<(), Box<dyn StdError>> {
    let budget = ByteBudget::try_new(1024 * 1024)?;
    let baseline = budget.used_bytes();
    let (entered, waiting) = mpsc::channel();
    let destination = Destination {
        entered,
        gate: Mutex::new(false),
        release: Condvar::new(),
        raw: Mutex::new(Vec::new()),
    };
    let raw = NgLogSink {
        user_data: ptr::from_ref(&destination).cast_mut().cast(),
        emit_json: Some(receive),
        emit_batch_json: None,
    };
    // SAFETY: The destination outlives actual return and join of this producer.
    let sink = unsafe { InstalledLogSink::new(raw) }.ok_or("invalid host log callback")?;
    let output = Arc::new(Output::default());
    assert_eq!(output.install(sink), NG_STATUS_OK);
    output.start(&Handle::current(), budget.clone())?;
    let capture = output
        .capture(1)
        .ok_or("capture budget unexpectedly full")?;
    assert_eq!(output.poll(), NG_STATUS_SHUTDOWN_INCOMPLETE);
    assert!(output.capture(1).is_none());
    capture.publish(&"recorded");
    drop(capture);
    waiting.recv_timeout(Duration::from_secs(2))?;
    assert!(budget.used_bytes() > baseline);
    assert_eq!(output.poll(), NG_STATUS_SHUTDOWN_INCOMPLETE);
    *destination
        .gate
        .lock()
        .map_err(|_| IoError::other("test gate poisoned"))? = true;
    destination.release.notify_all();
    time::timeout(Duration::from_secs(2), async {
        while output.poll() == NG_STATUS_SHUTDOWN_INCOMPLETE {
            task::yield_now().await;
        }
    })
    .await?;
    assert_eq!(output.poll(), NG_STATUS_OK);
    assert_eq!(output.install(sink), NG_STATUS_RESOURCE_RETIRED);
    assert_eq!(
        &*destination
            .raw
            .lock()
            .map_err(|_| IoError::other("test sink poisoned"))?,
        b"\"recorded\""
    );
    assert_eq!(budget.used_bytes(), baseline);
    Ok(())
}
