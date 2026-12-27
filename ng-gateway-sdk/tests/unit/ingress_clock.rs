//! A scheduler pause after the clock callback must not disconnect a live host.
use super::{receipt_tick, NorthwardError, NorthwardResult};
use std::time::{Duration, Instant};

#[test]
fn a_delayed_host_call_cannot_extend_the_deadline_or_reject_a_new_activation() -> NorthwardResult<()>
{
    let epoch = Instant::now();
    let at = |n| epoch + Duration::from_nanos(n);
    assert_eq!(receipt_tick(at(20), at(25), 80, at(80))?, 25);
    assert_eq!(receipt_tick(at(20), at(25), 80, at(83))?, 22);
    assert_eq!(receipt_tick(at(20), at(25), 80, at(30_000_000))?, 5);
    assert!(matches!(
        receipt_tick(at(20), at(19), 80, at(81)),
        Err(NorthwardError::NotConnected)
    ));
    assert!(receipt_tick(at(20), at(121), 80, at(81)).is_err());
    assert!(receipt_tick(at(20), at(120), 80, at(126)).is_err());
    Ok(())
}
