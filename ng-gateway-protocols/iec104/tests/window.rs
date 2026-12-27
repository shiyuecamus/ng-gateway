use ng_proto_iec104::{
    frame::Sequence,
    window::{Error, Limits, ReceiveAck, Window},
};
use std::{error::Error as StdError, time::Duration};

fn limits() -> Limits {
    Limits {
        maximum_pending: 3,
        maximum_bytes: 1024,
        receive_threshold: 2,
        acknowledgement_timeout: Duration::from_millis(100),
        receive_delay: Duration::from_millis(10),
    }
}

/// Application causality uses cumulative receipts even after complete wire wraps.
#[test]
fn cumulative_write_and_acknowledgement_receipts_do_not_wrap_or_advance_on_denial(
) -> Result<(), Box<dyn StdError>> {
    let start = Sequence::try_from(32766)?;
    let mut window = Window::new(limits(), start, start, Duration::ZERO)?;
    for ordinal in 1..=65539 {
        let sequence = window.send_sequence();
        window.written(sequence, 16, Duration::ZERO)?;
        assert_eq!(window.written_count(), ordinal);
        assert_eq!(window.acknowledged_count(), ordinal - 1);
        assert_eq!(
            window.acknowledge(sequence.next().next()),
            Err(Error::Acknowledgement)
        );
        assert_eq!(window.acknowledged_count(), ordinal - 1);
        window.acknowledge(sequence.next())?;
        assert_eq!(window.acknowledged_count(), ordinal);
        window.acknowledge(sequence.next())?;
        assert_eq!(window.acknowledged_count(), ordinal);
    }
    Ok(())
}

#[test]
fn invalid_configuration_and_byte_only_pressure_fail_closed() -> Result<(), Box<dyn StdError>> {
    let zero = Sequence::try_from(0)?;
    for mutation in 0..6 {
        let mut configured = limits();
        match mutation {
            0 => configured.maximum_pending = 0,
            1 => configured.maximum_pending = 32768,
            2 => configured.receive_threshold = 0,
            3 => configured.receive_threshold = 4,
            4 => configured.maximum_bytes = 11,
            _ => configured.acknowledgement_timeout = configured.receive_delay,
        }
        assert!(matches!(
            Window::new(configured, zero, zero, Duration::ZERO),
            Err(Error::Configuration)
        ));
    }
    let mut configured = limits();
    configured.maximum_bytes = 32;
    let mut window = Window::new(configured, zero, zero, Duration::ZERO)?;
    window.written(zero, 20, Duration::ZERO)?;
    assert_eq!(
        window.written(Sequence::try_from(1)?, 20, Duration::ZERO),
        Err(Error::Capacity)
    );
    assert_eq!(window.pending_bytes(), 20);
    assert_eq!(window.pending_count(), 1);
    assert_eq!(window.send_sequence(), Sequence::try_from(1)?);
    Ok(())
}

#[test]
fn invalid_information_sequence_or_ack_never_releases_pending_bytes(
) -> Result<(), Box<dyn StdError>> {
    let zero = Sequence::try_from(0)?;
    let one = Sequence::try_from(1)?;
    let mut window = Window::new(limits(), zero, zero, Duration::ZERO)?;
    window.written(zero, 16, Duration::from_millis(2))?;
    assert_eq!(
        window.received(one, one, Duration::from_millis(3)),
        Err(Error::ReceiveSequence)
    );
    assert_eq!(window.pending_count(), 1);
    assert_eq!(window.pending_bytes(), 16);
    assert_eq!(window.receive_sequence(), zero);
    assert_eq!(
        window.received(zero, Sequence::try_from(2)?, Duration::from_millis(3)),
        Err(Error::Acknowledgement)
    );
    assert_eq!(window.pending_bytes(), 16);
    assert_eq!(window.receive_sequence(), zero);
    assert_eq!(
        window.received(zero, one, Duration::from_millis(1)),
        Err(Error::Time)
    );
    assert_eq!(window.pending_bytes(), 16);
    window.received(zero, one, Duration::from_millis(3))?;
    assert_eq!(window.pending_bytes(), 0);
    assert_eq!(window.receive_sequence(), one);
    Ok(())
}

#[test]
fn completed_write_ack_wrap_and_expiry_preserve_exact_ownership() -> Result<(), Box<dyn StdError>> {
    let send = Sequence::try_from(32766)?;
    let receive = Sequence::try_from(0)?;
    let mut window = Window::new(limits(), send, receive, Duration::ZERO)?;
    for (sequence, bytes) in [(32766, 12), (32767, 13), (0, 14)] {
        window.written(Sequence::try_from(sequence)?, bytes, Duration::ZERO)?;
    }
    assert_eq!(window.pending_bytes(), 39);
    assert_eq!(window.available_slots(), 0);
    assert_eq!(
        window.acknowledge(Sequence::try_from(2)?),
        Err(Error::Acknowledgement)
    );
    assert_eq!(window.pending_bytes(), 39);
    assert_eq!(window.expired(Duration::from_millis(100))?, Some(send));
    assert_eq!(window.pending_count(), 3);
    window.acknowledge(Sequence::try_from(0)?)?;
    assert_eq!(window.pending_bytes(), 14);
    assert_eq!(window.pending_count(), 1);
    window.acknowledge(Sequence::try_from(1)?)?;
    assert_eq!(window.pending_bytes(), 0);
    assert_eq!(window.pending_count(), 0);
    Ok(())
}

#[test]
fn receive_delay_threshold_and_piggyback_use_first_reception_time() -> Result<(), Box<dyn StdError>>
{
    let zero = Sequence::try_from(0)?;
    let mut window = Window::new(limits(), zero, zero, Duration::ZERO)?;
    window.received(zero, zero, Duration::from_millis(5))?;
    assert_eq!(
        window.receive_acknowledgement(Duration::from_millis(14))?,
        ReceiveAck::At(Duration::from_millis(15))
    );
    assert_eq!(
        window.receive_acknowledgement(Duration::from_millis(15))?,
        ReceiveAck::Due
    );
    window.received(Sequence::try_from(1)?, zero, Duration::from_millis(6))?;
    assert_eq!(
        window.receive_acknowledgement(Duration::from_millis(6))?,
        ReceiveAck::Due
    );
    window.written(zero, 16, Duration::from_millis(7))?;
    assert_eq!(
        window.receive_acknowledgement(Duration::from_millis(100))?,
        ReceiveAck::Idle
    );
    assert_eq!(
        window.received(Sequence::try_from(2)?, zero, Duration::from_millis(6)),
        Err(Error::Time)
    );
    assert_eq!(window.receive_sequence(), Sequence::try_from(2)?);
    Ok(())
}

#[test]
fn count_bytes_wrong_sequence_and_time_denials_are_atomic() -> Result<(), Box<dyn StdError>> {
    let zero = Sequence::try_from(0)?;
    let mut constrained = limits();
    constrained.maximum_pending = 1;
    constrained.receive_threshold = 1;
    constrained.maximum_bytes = 255;
    let mut window = Window::new(constrained, zero, zero, Duration::ZERO)?;
    assert_eq!(
        window.written(Sequence::try_from(1)?, 16, Duration::ZERO),
        Err(Error::WriteSequence)
    );
    assert_eq!(window.pending_count(), 0);
    assert_eq!(window.pending_bytes(), 0);
    window.written(zero, 255, Duration::from_millis(1))?;
    assert_eq!(
        window.written(Sequence::try_from(1)?, 16, Duration::from_millis(2)),
        Err(Error::Capacity)
    );
    assert_eq!(window.pending_count(), 1);
    assert_eq!(window.pending_bytes(), 255);
    window.acknowledge(Sequence::try_from(1)?)?;
    assert_eq!(
        window.written(Sequence::try_from(1)?, 16, Duration::ZERO),
        Err(Error::Time)
    );
    assert_eq!(window.pending_bytes(), 0);
    Ok(())
}
