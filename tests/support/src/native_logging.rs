//! Counting sink for independently loaded native test fixtures.

use ng_gateway_sdk::ffi::abi::{NgLogSink, NG_STATUS_OK};
use std::{
    ffi::c_void,
    ptr,
    sync::atomic::{AtomicU64, Ordering},
};

static RECEIVED_BYTES: AtomicU64 = AtomicU64::new(0);

extern "C" fn report(_: *mut c_void, payload: *const u8, bytes: u64) {
    if !payload.is_null() {
        RECEIVED_BYTES.fetch_add(bytes, Ordering::Relaxed);
    }
}

/// Provide a complete sink whose context survives every retained fixture image.
///
/// # Safety
/// The callback must come from the same verified image's log table and remain alive.
pub unsafe fn install_counting_sink(
    set_log_sink: unsafe extern "C" fn(NgLogSink) -> u32,
) -> Result<(), u32> {
    let sink = NgLogSink {
        user_data: ptr::from_ref(&RECEIVED_BYTES).cast_mut().cast(),
        emit_json: Some(report),
        emit_batch_json: Some(report),
    };
    // SAFETY: The original fixture supplies the verified slot and this sink has static lifetime.
    let status = unsafe { set_log_sink(sink) };
    if status == NG_STATUS_OK {
        Ok(())
    } else {
        Err(status)
    }
}
