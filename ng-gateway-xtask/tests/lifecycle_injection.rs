//! Compile the private lifecycle fixture in an isolated test executable.
#[path = "fixtures/abort_after_ready.rs"]
mod fixture;

use std::{env, io::ErrorKind as StdErrorKind};

#[test]
fn missing_trigger_refuses_to_arm_the_lifecycle_fault() {
    // Never arm a fault against a trigger inherited from the caller.
    assert!(env::var_os("NG_GATEWAY_ISOLATED_ABORT_TRIGGER").is_none());
    let error = fixture::arm().expect_err("a missing trigger must fail before spawning");
    assert_eq!(error.kind(), StdErrorKind::Other);
    assert_eq!(error.to_string(), "missing isolated process trigger");
}
