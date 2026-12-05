use super::{InstalledLogSink, NgLogSink};
use std::{
    cell::Cell,
    ffi::c_void,
    io::{Error as IoError, Result as StdResult},
    ptr, thread,
};

type Observation = Option<(usize, usize, u64)>;

thread_local! {
    static EVENT: Cell<Observation> = const { Cell::new(None) };
    static BATCH: Cell<Observation> = const { Cell::new(None) };
}

extern "C" fn event(context: *mut c_void, data: *const u8, length: u64) {
    EVENT.set(Some((context.addr(), data.addr(), length)));
}

extern "C" fn batch(context: *mut c_void, data: *const u8, length: u64) {
    BATCH.set(Some((context.addr(), data.addr(), length)));
}

#[test]
fn worker_borrows_original_slices() -> StdResult<()> {
    static MARKER: u8 = 7;
    let context = ptr::from_ref(&MARKER).cast_mut().cast::<c_void>();
    let table = || NgLogSink {
        user_data: context,
        emit_json: Some(event),
        emit_batch_json: Some(batch),
    };
    // SAFETY: The static context and both callbacks outlive all workers. Each
    // callback records only addresses and lengths during the synchronous borrow.
    let (sink, single, missing_event) = unsafe {
        (
            InstalledLogSink::new(table()),
            InstalledLogSink::new(NgLogSink {
                emit_batch_json: None,
                ..table()
            }),
            InstalledLogSink::new(NgLogSink {
                emit_json: None,
                ..table()
            }),
        )
    };
    assert!(missing_event.is_none());
    let sink = sink.ok_or_else(|| IoError::other("valid batch log table was refused"))?;
    let single = single.ok_or_else(|| IoError::other("valid event log table was refused"))?;
    assert!(sink.batches());
    assert!(!single.batches());
    let context_address = context.addr();
    thread::scope(|scope| {
        let shared = &sink;
        scope
            .spawn(move || {
                let message = [1_u8, 2];
                let messages = [3_u8, 4, 5, 6];
                single.emit_event(&message);
                assert_eq!(
                    EVENT.take(),
                    Some((context_address, message.as_ptr().addr(), 2))
                );
                single.emit_batch(&messages);
                assert_eq!(BATCH.take(), None);
                shared.emit_batch(&messages);
                assert_eq!(
                    BATCH.take(),
                    Some((context_address, messages.as_ptr().addr(), 4))
                );
            })
            .join()
            .map_err(|_| IoError::other("log sink worker failed"))
    })
}
