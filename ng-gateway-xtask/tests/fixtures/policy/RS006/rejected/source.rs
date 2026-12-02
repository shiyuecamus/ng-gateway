#![allow(dead_code, unused_variables, reason = "Exercises both rustc lint names")]

#[allow(unused_imports)]
use std::pin::Pin;

#[cfg_attr(all(unix, not(windows)), cfg_attr(all(), expect(clippy::unwrap_used)))]
pub fn value() -> usize {
    Some(3).unwrap()
}

#[allow(warnings)]
fn unrelated() {}
