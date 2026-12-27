//! Check ownership in both close orders with the actual commissioning channels.
use super::{ByteBudget, ByteLease, Writers};
use futures::FutureExt;
use std::error::Error;

#[test]
fn occupied_command_rejects_and_late_sender_retains_queue() -> Result<(), Box<dyn Error>> {
    let budget = ByteBudget::try_new(1024 * 1024)?;
    let start = budget.used_bytes();
    let (tx, rx) = Writers::Serialized.open::<ByteLease>(&budget, 1)?;
    let armed = budget.used_bytes();
    assert!(armed > start);
    let mut credit = budget.reserve(1234).ok_or("payload admission")?;
    assert!(credit.grow(1));
    assert!(tx.channel.try_send(credit).is_ok());
    assert!(tx.channel.try_reserve().is_err());
    assert_eq!(budget.used_bytes(), armed + 1235);
    drop(rx);
    assert!(tx.channel.is_closed());
    assert_eq!(budget.used_bytes(), armed);
    drop(tx);
    assert_eq!(budget.used_bytes(), start);
    Ok(())
}

#[test]
fn outstanding_confirmation_drain_owns_bytes_through_final_consumer() -> Result<(), Box<dyn Error>>
{
    let budget = ByteBudget::try_new(4 * 1024 * 1024)?;
    let start = budget.used_bytes();
    let (tx, mut rx) = Writers::Concurrent.open::<ByteLease>(&budget, 128)?;
    let armed = budget.used_bytes();
    assert!(armed > start);
    let permit = tx.channel.try_reserve().map_err(|_| "queue admission")?;
    rx.channel.close();
    assert!(tx.channel.try_reserve().is_err());
    assert!(rx.channel.recv().now_or_never().is_none());
    permit.send(budget.reserve(99).ok_or("payload")?);
    drop(tx);
    let credit = rx.channel.try_recv()?;
    assert!(matches!(rx.channel.recv().now_or_never(), Some(None)));
    assert_eq!(budget.used_bytes(), armed + 99);
    drop(rx);
    assert_eq!(budget.used_bytes(), start + 99);
    drop(credit);
    assert_eq!(budget.used_bytes(), start);
    Ok(())
}

#[test]
fn exhausted_mailbox_rejects_before_queue_or_partial_lease_can_escape() -> Result<(), Box<dyn Error>>
{
    let budget = ByteBudget::try_new(1024 * 1024)?;
    let start = budget.used_bytes();
    for writers in [Writers::Serialized, Writers::Concurrent] {
        assert!(writers.open::<u64>(&budget, 0).is_err());
        assert!(writers.open::<u64>(&budget, usize::MAX).is_err());
        let (tx, rx) = writers.open::<u64>(&budget, 33)?;
        let required = budget.used_bytes() - start;
        drop((tx, rx));
        let remainder = budget
            .reserve(budget.limit() - start - required + 1)
            .ok_or("hold")?;
        let held = budget.used_bytes();
        assert!(writers.open::<u64>(&budget, 33).is_err());
        assert_eq!(budget.used_bytes(), held);
        drop(remainder);
        assert_eq!(budget.used_bytes(), start);
    }
    Ok(())
}
