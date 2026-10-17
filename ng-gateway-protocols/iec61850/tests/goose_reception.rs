//! Original packet arrival bounds TAL; mutable supervision follows actual processing.

use ng_proto_iec61850::{
    error::ProtocolError,
    goose::supervision::{Decision, Observation, Policy, Reception, Supervisor},
};

#[test]
fn delayed_processing_preserves_original_deadline_after_a_later_timer_tick(
) -> Result<(), ProtocolError> {
    let mut source = Supervisor::new(Policy {
        tal_multiplier: 1,
        offset_ms: 0,
        max_tal_ms: 5000,
    })?;
    source.advance(100)?;
    assert_eq!(
        source.observe(
            Observation {
                state_number: 1,
                sequence_number: 0,
                time_allowed_to_live: 200
            },
            Reception {
                received_at_ms: 50,
                processed_at_ms: 100
            }
        )?,
        Decision::Baseline
    );
    assert_eq!(source.deadline_ms(), Some(250));
    assert!(!source.advance(249)?);
    assert!(source.advance(250)?);
    Ok(())
}

#[test]
fn an_expired_queued_baseline_never_acquires_counters_or_an_epoch() -> Result<(), ProtocolError> {
    let mut source = Supervisor::new(Policy {
        tal_multiplier: 1,
        offset_ms: 0,
        max_tal_ms: 5000,
    })?;
    assert_eq!(
        source.observe(
            Observation {
                state_number: 1,
                sequence_number: 0,
                time_allowed_to_live: 50
            },
            Reception {
                received_at_ms: 50,
                processed_at_ms: 100
            }
        )?,
        Decision::ExpiredObservation
    );
    assert!(source.last_observation().is_none());
    assert_eq!(source.source_epoch(), 0);
    assert_eq!(source.deadline_ms(), None);
    Ok(())
}

#[test]
fn an_expired_retransmission_cannot_revive_a_delivered_baseline() -> Result<(), ProtocolError> {
    let mut source = Supervisor::new(Policy {
        tal_multiplier: 1,
        offset_ms: 0,
        max_tal_ms: 5000,
    })?;
    let first = Observation {
        state_number: 1,
        sequence_number: 0,
        time_allowed_to_live: 100,
    };
    source.observe(
        first,
        Reception {
            received_at_ms: 10,
            processed_at_ms: 10,
        },
    )?;
    assert_eq!(
        source.observe(
            Observation {
                sequence_number: 1,
                ..first
            },
            Reception {
                received_at_ms: 20,
                processed_at_ms: 120
            }
        )?,
        Decision::ExpiredObservation
    );
    assert!(source.is_stale());
    assert_eq!(source.last_observation(), Some(first));
    assert_eq!(source.deadline_ms(), Some(110));
    assert_eq!(source.source_epoch(), 1);
    Ok(())
}

#[test]
fn future_arrival_is_rejected_and_processing_still_must_be_monotonic() -> Result<(), ProtocolError>
{
    let mut source = Supervisor::new(Policy {
        tal_multiplier: 1,
        offset_ms: 0,
        max_tal_ms: 5000,
    })?;
    let observation = Observation {
        state_number: 1,
        sequence_number: 0,
        time_allowed_to_live: 100,
    };
    assert_eq!(
        source.observe(
            observation,
            Reception {
                received_at_ms: 101,
                processed_at_ms: 100
            }
        )?,
        Decision::InvalidObservation
    );
    assert!(matches!(
        source.observe(
            observation,
            Reception {
                received_at_ms: 80,
                processed_at_ms: 99
            }
        ),
        Err(ProtocolError::NonMonotonicTime)
    ));
    assert_eq!(source.source_epoch(), 0);
    Ok(())
}
