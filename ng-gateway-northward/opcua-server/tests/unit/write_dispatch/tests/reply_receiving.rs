//! Pure reply receiving ownership; no control execution or Session is started.

use super::*;
use std::{
    error::Error as StdError,
    io::{Error as IoError, ErrorKind as StdErrorKind},
    panic::{catch_unwind, AssertUnwindSafe},
};

type TestResult = Result<(), Box<dyn StdError>>;

/// Typed reply status is independent of message text and retains the original storage owner.
#[test]
fn received_reply_mapping_and_fixed_failures_keep_receipts_without_control_execution() -> TestResult
{
    let original = ByteBudget::try_new(1024 * 1024)?;
    let root_only = original.used_bytes();
    let receiving = Shared::try_new(&original, || {
        DataLease::from(ByteLease::new(original.clone()))
    })?;
    for (kind, expected) in [
        (WritePointErrorKind::NotFound, StatusCode::BadNodeIdUnknown),
        (WritePointErrorKind::NotWritable, StatusCode::BadNotWritable),
        (
            WritePointErrorKind::AccessDenied,
            StatusCode::BadUserAccessDenied,
        ),
        (
            WritePointErrorKind::TypeMismatch,
            StatusCode::BadTypeMismatch,
        ),
        (WritePointErrorKind::OutOfRange, StatusCode::BadOutOfRange),
        (
            WritePointErrorKind::InvalidState,
            StatusCode::BadInvalidState,
        ),
        (WritePointErrorKind::QueueTimeout, StatusCode::BadTimeout),
        (
            WritePointErrorKind::NotConnected,
            StatusCode::BadNotConnected,
        ),
        (
            WritePointErrorKind::InvalidRequest,
            StatusCode::BadInvalidArgument,
        ),
        (
            WritePointErrorKind::DriverError,
            StatusCode::BadInternalError,
        ),
    ] {
        let failure = WriteDispatchFailure::rejected(
            &receiving,
            kind,
            "peer DISCONNECTED, timeout, not writeable, ΟΣ İ",
            88,
            3,
        );
        assert_eq!(failure.status_code(), expected);
        let before = original.used_bytes();
        let pressure = original
            .reserve(original.limit() - before)
            .ok_or_else(|| IoError::from(StdErrorKind::OutOfMemory))?;
        assert_eq!(failure.status_code(), expected);
        drop(pressure);
        assert_eq!(original.used_bytes(), before);
        drop(failure);
    }
    let before = original.used_bytes();
    let pressure = original
        .reserve(original.limit() - original.used_bytes())
        .ok_or_else(|| IoError::from(StdErrorKind::OutOfMemory))?;
    let failure = WriteDispatchFailure::formatted(
        &receiving,
        StatusCode::BadInternalError,
        format_args!("copy must be refused"),
        |reason| NorthwardError::GatewayError { reason },
    );
    assert!(matches!(
        failure.as_ref(),
        NorthwardError::MemoryAdmission { .. }
    ));
    assert_eq!(failure.status_code(), StatusCode::BadResourceUnavailable);
    drop(pressure);
    assert_eq!(original.used_bytes(), before);
    drop(receiving);
    assert!(original.used_bytes() > root_only);
    drop(failure);
    assert_eq!(original.used_bytes(), root_only);

    for poison in [false, true] {
        // Reuse only disconnected metadata/cache construction. Never dispatch a write,
        // start a server, enqueue a command or establish a Session.
        let (dispatcher, _events, _node, _incarnation) =
            fixture(DataType::Boolean, 1, 16, Transform::default())?;
        let original = ByteBudget::try_new(1024 * 1024)?;
        let baseline = original.used_bytes();
        let request_id = "pure-reply-target".to_owned();
        let receiving = response_credit(&original, &request_id, ["device", "value"]);
        let message = receiving.format(format_args!("pure fixture rejection"))?;
        let data = Arc::new(NorthwardData::WritePointResponse(
            WritePointResponse::rejected(
                WritePointResponseTarget {
                    request_id: request_id.clone(),
                    point_id: 88,
                    device_id: 3,
                    device_name: Arc::from("device"),
                    point_key: Arc::from("value"),
                },
                WritePointError::new(WritePointErrorKind::InvalidRequest, message),
                Utc::now(),
                receiving.clone(),
            ),
        ));
        if poison {
            let poisoned = catch_unwind(AssertUnwindSafe(|| {
                let _guard = dispatcher
                    .pending
                    .lock()
                    .expect("pure metadata fixture starts unpoisoned");
                panic!("poison pure pending metadata only");
            }));
            assert!(poisoned.is_err());
        } else {
            let (reply, _wait) = oneshot::channel();
            dispatcher
                .pending
                .lock()
                .map_err(owner_error)?
                .requests
                .insert(
                    request_id,
                    PendingWrite {
                        point_id: 7,
                        device_id: 3,
                        value_bytes: 0,
                        reply,
                    },
                );
        }
        // Exercise refusal at each actual received-error birth, then recover on
        // the same source reply and original domain without running control.
        let pressure = original
            .reserve(original.limit() - original.used_bytes())
            .ok_or_else(|| IoError::from(StdErrorKind::OutOfMemory))?;
        let refused = dispatcher
            .on_write_point_response(Arc::clone(&data).into())
            .err()
            .ok_or("full received-error domain unexpectedly admitted a message")?;
        assert!(matches!(refused, NorthwardError::MemoryAdmission { .. }));
        drop(refused);
        drop(pressure);
        let error = dispatcher
            .on_write_point_response(data.into())
            .err()
            .ok_or("fixed received failure was not returned")?;
        assert!(matches!(&error, NorthwardError::ReceivedGatewayError(_)));
        let expected = if poison {
            "OPC UA pending write owner is poisoned"
        } else {
            "Write response target differs from the admitted request"
        };
        assert_eq!(error.to_string(), format!("Gateway error: {expected}"));
        drop(receiving);
        assert!(original.used_bytes() > baseline);
        drop(error);
        assert_eq!(original.used_bytes(), baseline);
    }
    Ok(())
}
