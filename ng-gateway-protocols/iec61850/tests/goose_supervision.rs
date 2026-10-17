use ng_proto_iec61850::{
    error::ProtocolError,
    goose::supervision::{Decision, Observation, Policy, Supervisor},
};

fn observation(state_number: u32, sequence_number: u32) -> Observation {
    Observation {
        state_number,
        sequence_number,
        time_allowed_to_live: 1000,
    }
}

fn supervisor() -> Result<Supervisor, ProtocolError> {
    Supervisor::new(Policy {
        tal_multiplier: 2,
        offset_ms: 20,
        max_tal_ms: 120_000,
    })
}

#[test]
fn only_accepted_progress_renews_the_explicit_profile_deadline() -> Result<(), ProtocolError> {
    let mut source = supervisor()?;
    assert_eq!(
        source.observe(
            observation(1, 0),
            ng_proto_iec61850::goose::supervision::Reception {
                received_at_ms: 100,
                processed_at_ms: 100
            }
        )?,
        Decision::Baseline
    );
    assert_eq!(source.deadline_ms(), Some(2120));
    assert_eq!(source.source_epoch(), 1);
    assert_eq!(
        source.observe(
            observation(1, 0),
            ng_proto_iec61850::goose::supervision::Reception {
                received_at_ms: 2000,
                processed_at_ms: 2000
            }
        )?,
        Decision::Duplicate
    );
    assert_eq!(source.deadline_ms(), Some(2120));
    assert!(!source.advance(2119)?);
    assert!(source.advance(2120)?);
    assert!(source.is_stale());
    assert!(!source.advance(2121)?);
    assert_eq!(
        source.observe(
            observation(1, 0),
            ng_proto_iec61850::goose::supervision::Reception {
                received_at_ms: 2200,
                processed_at_ms: 2200
            }
        )?,
        Decision::Duplicate
    );
    assert!(source.is_stale());
    assert_eq!(
        source.observe(
            observation(1, 1),
            ng_proto_iec61850::goose::supervision::Reception {
                received_at_ms: 2201,
                processed_at_ms: 2201
            }
        )?,
        Decision::Recovered
    );
    assert_eq!(source.source_epoch(), 2);
    assert_eq!(source.deadline_ms(), Some(4221));
    assert!(!source.is_stale());
    Ok(())
}

#[test]
fn nonzero_state_and_sequence_wraps_have_no_synthetic_loss() -> Result<(), ProtocolError> {
    let mut source = supervisor()?;
    source.observe(
        observation(u32::MAX, u32::MAX),
        ng_proto_iec61850::goose::supervision::Reception {
            received_at_ms: 0,
            processed_at_ms: 0,
        },
    )?;
    assert_eq!(
        source.observe(
            observation(u32::MAX, 1),
            ng_proto_iec61850::goose::supervision::Reception {
                received_at_ms: 1,
                processed_at_ms: 1
            }
        )?,
        Decision::Retransmission {
            skipped_sequences: 0
        }
    );
    assert_eq!(
        source.observe(
            observation(1, 0),
            ng_proto_iec61850::goose::supervision::Reception {
                received_at_ms: 2,
                processed_at_ms: 2
            }
        )?,
        Decision::StateChanged { skipped_states: 0 }
    );
    assert_eq!(
        source.observe(
            observation(1, 4),
            ng_proto_iec61850::goose::supervision::Reception {
                received_at_ms: 3,
                processed_at_ms: 3
            }
        )?,
        Decision::Retransmission {
            skipped_sequences: 3
        }
    );
    assert_eq!(
        source.observe(
            observation(4, 0),
            ng_proto_iec61850::goose::supervision::Reception {
                received_at_ms: 4,
                processed_at_ms: 4
            }
        )?,
        Decision::StateChanged { skipped_states: 2 }
    );
    assert_eq!(source.source_epoch(), 1);
    Ok(())
}

#[test]
fn late_and_invalid_traffic_cannot_keep_a_dead_source_current() -> Result<(), ProtocolError> {
    let mut source = supervisor()?;
    source.observe(
        observation(30, 2),
        ng_proto_iec61850::goose::supervision::Reception {
            received_at_ms: 0,
            processed_at_ms: 0,
        },
    )?;
    for (now, frame) in [
        (100, observation(29, 4)),
        (200, observation(30, 0)),
        (300, observation(30, 1)),
        (400, observation(0, 3)),
    ] {
        let result = source.observe(
            frame,
            ng_proto_iec61850::goose::supervision::Reception {
                received_at_ms: now,
                processed_at_ms: now,
            },
        )?;
        assert!(matches!(
            result,
            Decision::LateOrAmbiguous | Decision::InvalidObservation
        ));
        assert_eq!(source.deadline_ms(), Some(2020));
    }
    assert!(source.advance(2020)?);
    assert_eq!(
        source.observe(
            observation(30, 1),
            ng_proto_iec61850::goose::supervision::Reception {
                received_at_ms: 2021,
                processed_at_ms: 2021
            }
        )?,
        Decision::LateOrAmbiguous
    );
    assert!(source.is_stale());
    assert_eq!(
        source.observe(
            observation(1, 0),
            ng_proto_iec61850::goose::supervision::Reception {
                received_at_ms: 2022,
                processed_at_ms: 2022
            }
        )?,
        Decision::Recovered
    );
    assert_eq!(source.source_epoch(), 2);
    // A counter decrease is an ordering fact; it never claims a detected attack.
    assert_eq!(
        source.observe(
            observation(u32::MAX, 1),
            ng_proto_iec61850::goose::supervision::Reception {
                received_at_ms: 2023,
                processed_at_ms: 2023
            }
        )?,
        Decision::LateOrAmbiguous
    );
    Ok(())
}

#[test]
fn backwards_time_and_overflow_do_not_install_a_new_baseline() -> Result<(), ProtocolError> {
    let mut source = supervisor()?;
    source.observe(
        observation(3, 1),
        ng_proto_iec61850::goose::supervision::Reception {
            received_at_ms: 10,
            processed_at_ms: 10,
        },
    )?;
    assert_eq!(
        source.observe(
            observation(3, 2),
            ng_proto_iec61850::goose::supervision::Reception {
                received_at_ms: 9,
                processed_at_ms: 9
            }
        ),
        Err(ProtocolError::NonMonotonicTime)
    );
    assert_eq!(source.deadline_ms(), Some(2030));
    assert_eq!(
        source.observe(
            observation(4, 0),
            ng_proto_iec61850::goose::supervision::Reception {
                received_at_ms: u64::MAX,
                processed_at_ms: u64::MAX
            }
        ),
        Err(ProtocolError::DeadlineOverflow)
    );
    assert_eq!(source.deadline_ms(), Some(2030));
    assert_eq!(source.source_epoch(), 1);
    assert!(source.is_stale());
    Ok(())
}

#[test]
fn real_and_simulated_supervisors_have_separate_timing_and_baselines() -> Result<(), ProtocolError>
{
    let mut real = supervisor()?;
    let mut simulated = Supervisor::new(Policy {
        tal_multiplier: 1,
        offset_ms: 0,
        max_tal_ms: 10_000,
    })?;
    real.observe(
        observation(3, 0),
        ng_proto_iec61850::goose::supervision::Reception {
            received_at_ms: 0,
            processed_at_ms: 0,
        },
    )?;
    simulated.observe(
        observation(40, 0),
        ng_proto_iec61850::goose::supervision::Reception {
            received_at_ms: 100,
            processed_at_ms: 100,
        },
    )?;
    assert!(simulated.advance(1100)?);
    assert!(!real.advance(1100)?);
    assert!(simulated.is_stale());
    assert!(!real.is_stale());
    Ok(())
}
