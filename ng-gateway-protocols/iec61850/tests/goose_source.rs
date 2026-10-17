use ng_proto_iec61850::{
    asn1::{
        self,
        retention::{Budget, Limits as RetentionLimits, Pool},
        DecodeBudget,
    },
    error::ProtocolError,
    goose::{
        binding::{Binding, Declaration, Rejection},
        source::{
            Admission, Commit, Guard, Identity, Ignored, Invalidation, Outcome, Plan, Policy,
            Status,
        },
        supervision::Policy as TimingPolicy,
        wire::{self, EthernetHeader, Frame, Header, Vlan},
    },
    mms::{data::Data, model::Shape},
};
use std::{error::Error, mem, sync::Arc};

type TestResult<T = ()> = Result<T, Box<dyn Error>>;

#[test]
fn retired_capture_keeps_delivered_evidence_but_cannot_allocate_another_epoch() -> TestResult {
    let pool = Pool::new(128 * 1024)?;
    let mut source = guard(&pool, 0)?;
    deliver(&mut source, frame(1, 0, false)?, 0)?;
    let epoch = source.source_epoch();
    let retained = pool.used_bytes();
    source.retire();
    assert_eq!(source.status(), Status::Recovering);
    assert_eq!(source.next_deadline_ms(), None);
    assert_eq!(source.invalidation(), Some(Invalidation::CaptureRetired));
    for sequence in [1, 2, 3] {
        assert!(matches!(
            source.plan(
                frame(1, sequence, false)?,
                ng_proto_iec61850::goose::supervision::Reception {
                    received_at_ms: 10,
                    processed_at_ms: 20
                }
            )?,
            Outcome::Ignored(Ignored::RetiredCapture)
        ));
    }
    assert_eq!(source.source_epoch(), epoch);
    assert_eq!(pool.used_bytes(), retained);
    assert!(source.baseline().is_some());
    drop(source);
    assert_eq!(pool.used_bytes(), 0);
    Ok(())
}
const MEMBERS: [Shape; 4] = [Shape::Boolean, Shape::Bits(13), Shape::Utc, Shape::Boolean];

fn limits() -> RetentionLimits {
    RetentionLimits {
        max_depth: 16,
        max_nodes: 4096,
        max_bytes: 64 * 1024,
    }
}

fn guard(pool: &Arc<Pool>, reserved_one: u16) -> TestResult<Guard> {
    guard_bound(
        pool,
        reserved_one,
        Identity {
            scope: 1,
            model_generation: 1,
            capture_generation: 1,
            source_index: u32::from(reserved_one >> 15),
        },
    )
}

fn guard_bound(pool: &Arc<Pool>, reserved_one: u16, identity: Identity) -> TestResult<Guard> {
    Ok(Guard::new(
        identity,
        Binding::new(
            Declaration {
                ethernet: EthernetHeader {
                    source: [2, 17, 34, 51, 68, 85],
                    destination: [1, 12, 205, 1, 0, 1],
                    vlan: Vlan::Tagged {
                        identifier: 0,
                        priority: 5,
                        drop_eligible: false,
                    },
                },
                header: Header {
                    app_id: 0x1000,
                    reserved_one,
                    reserved_two: 0,
                },
                control_block_reference: "FixtureLD/LLN0$GO$events".into(),
                data_set_reference: "FixtureLD/LLN0$values".into(),
                goose_id: Some("fixture-events".into()),
                configuration_revision: 42,
                pdu_flag: false,
                members: MEMBERS.into(),
            },
            binding_limits(),
        )?,
        Policy {
            timing: TimingPolicy {
                tal_multiplier: 1,
                offset_ms: 0,
                max_tal_ms: 5000,
            },
            retention: limits(),
            recovery_confirmations: 2,
        },
        Arc::clone(pool),
    )?)
}

fn bytes() -> TestResult<Vec<u8>> {
    let text = include_str!("fixtures/goose_peer_vectors.txt")
        .lines()
        .find_map(|line| line.strip_prefix("vlan_zero="))
        .ok_or("missing independent publisher frame")?;
    Ok((0..text.len())
        .step_by(2)
        .map(|at| u8::from_str_radix(&text[at..at + 2], 16))
        .collect::<Result<_, _>>()?)
}

fn frame(state: u32, sequence: u32, value: bool) -> TestResult<Frame<'static>> {
    let bytes = bytes()?;
    let mut decode = DecodeBudget::new(asn1::Limits::default())?;
    let mut frame = wire::Envelope::parse(
        &bytes,
        bytes.len(),
        (wire::Limits::default()).max_frame_bytes,
    )
    .and_then(|envelope| envelope.decode(wire::Limits::default(), &mut decode))?;
    frame.pdu.state_number = state;
    frame.pdu.sequence_number = sequence;
    frame.pdu.members[3] = Data::Boolean(value);
    Ok(frame.retain(&mut Budget::new(limits())?)?)
}

fn complete(plan: Plan<'_>, now_ms: u64) -> TestResult<Commit> {
    let window = plan.window();
    Ok(plan.commit(
        Admission {
            window,
            admitted_at_ms: window.received_at_ms,
        },
        now_ms,
    )?)
}

fn deliver(guard: &mut Guard, frame: Frame<'_>, now_ms: u64) -> TestResult<Commit> {
    let Outcome::Plan(plan) = guard.plan(
        frame,
        ng_proto_iec61850::goose::supervision::Reception {
            received_at_ms: now_ms,
            processed_at_ms: now_ms,
        },
    )?
    else {
        return Err("complete plan required".into());
    };
    complete(plan, now_ms)
}

#[test]
fn complete_capture_is_owned_before_reuse_and_retransmission_allocates_no_retained_storage(
) -> TestResult {
    let pool = Pool::new(128 * 1024)?;
    let mut source = guard(&pool, 0)?;
    assert_eq!(source.status(), Status::Unknown);
    let mut captured = bytes()?;
    let mut decode = DecodeBudget::new(asn1::Limits::default())?;
    let packet = wire::Envelope::parse(
        &captured,
        captured.len(),
        (wire::Limits::default()).max_frame_bytes,
    )
    .and_then(|envelope| envelope.decode(wire::Limits::default(), &mut decode))?;
    let Outcome::Plan(plan) = source.plan(
        packet,
        ng_proto_iec61850::goose::supervision::Reception {
            received_at_ms: 0,
            processed_at_ms: 0,
        },
    )?
    else {
        return Err("initial plan missing".into());
    };
    captured.fill(0);
    assert_eq!(plan.frame()?.pdu.members[3], Data::Boolean(true));
    assert!(pool.used_bytes() > 0);
    assert_eq!(complete(plan, 0)?.source_epoch, 1);
    assert_eq!(source.status(), Status::Active);
    let charge = pool.used_bytes();
    let state_ptr = source.baseline().ok_or("no baseline")?.pdu.members.as_ptr();
    assert_eq!(
        deliver(&mut source, frame(1, 1, true)?, 100)?.source_epoch,
        1
    );
    assert_eq!(pool.used_bytes(), charge);
    assert_eq!(source.retained_bytes(), charge);
    assert_eq!(
        source.baseline().ok_or("no baseline")?.pdu.members.as_ptr(),
        state_ptr
    );
    assert_eq!(source.next_deadline_ms(), Some(1100));
    assert!(matches!(
        source.plan(
            frame(1, 1, true)?,
            ng_proto_iec61850::goose::supervision::Reception {
                received_at_ms: 1000,
                processed_at_ms: 1000
            }
        )?,
        Outcome::Ignored(Ignored::Duplicate)
    ));
    assert_eq!(source.next_deadline_ms(), Some(1100));
    drop(source);
    assert_eq!(pool.used_bytes(), 0);
    Ok(())
}

#[test]
fn every_mismatch_advances_time_without_replacing_or_renewing_the_delivered_baseline() -> TestResult
{
    let pool = Pool::new(128 * 1024)?;
    let mut source = guard(&pool, 0)?;
    deliver(&mut source, frame(1, 0, true)?, 0)?;
    for (case, expected) in [
        (0, Rejection::Identity),
        (1, Rejection::Flags),
        (2, Rejection::Commissioning),
        (3, Rejection::ConfigurationRevision),
        (4, Rejection::Members),
    ] {
        let mut packet = frame(1, case + 1, true)?;
        match case {
            0 => packet.ethernet.source[5] ^= 1,
            1 => packet.header.reserved_one = 0x8000,
            2 => packet.pdu.needs_commissioning = Some(true),
            3 => packet.pdu.configuration_revision += 1,
            4 => packet.pdu.members[1] = Data::Boolean(true),
            _ => return Err("unknown mismatch case".into()),
        }
        assert!(
            matches!(source.plan(packet, ng_proto_iec61850::goose::supervision::Reception { received_at_ms: 1000 + u64::from(case), processed_at_ms: 1000 + u64::from(case) })?, Outcome::Ignored(Ignored::Binding(actual)) if actual == expected)
        );
        assert_eq!(source.status(), Status::Expired);
        assert_eq!(source.source_epoch(), 1);
        assert_eq!(
            source.baseline().ok_or("no baseline")?.pdu.members[3],
            Data::Boolean(true)
        );
        assert_eq!(source.next_deadline_ms(), None);
    }
    assert!(!source.advance(1005)?);
    Ok(())
}

#[test]
fn same_state_conflict_is_visible_and_requires_complete_forward_progress_recovery() -> TestResult {
    let pool = Pool::new(128 * 1024)?;
    let mut source = guard(&pool, 0)?;
    deliver(&mut source, frame(10, 7, true)?, 0)?;
    assert!(matches!(
        source.plan(
            frame(10, 8, false)?,
            ng_proto_iec61850::goose::supervision::Reception {
                received_at_ms: 1,
                processed_at_ms: 1
            }
        )?,
        Outcome::Ignored(Ignored::PayloadConflict)
    ));
    assert_eq!(source.invalidation(), Some(Invalidation::PayloadConflict));
    assert_eq!(source.status(), Status::Recovering);
    assert_eq!(
        source.baseline().ok_or("no baseline")?.pdu.members[3],
        Data::Boolean(true)
    );
    assert!(matches!(
        source.plan(
            frame(10, 8, false)?,
            ng_proto_iec61850::goose::supervision::Reception {
                received_at_ms: 2,
                processed_at_ms: 2
            }
        )?,
        Outcome::Probing {
            confirmations: 1,
            required: 2
        }
    ));
    let Outcome::Plan(plan) = source.plan(
        frame(10, 9, false)?,
        ng_proto_iec61850::goose::supervision::Reception {
            received_at_ms: 3,
            processed_at_ms: 3,
        },
    )?
    else {
        return Err("confirmed recovery missing".into());
    };
    assert_eq!(plan.frame()?.pdu.members[3], Data::Boolean(false));
    assert_eq!(plan.window().source_epoch, 2);
    complete(plan, 3)?;
    assert_eq!(source.status(), Status::Active);
    assert_eq!(source.source_epoch(), 2);
    assert_eq!(source.invalidation(), None);
    Ok(())
}

#[test]
fn timeout_restart_with_reused_counters_cannot_publish_after_one_frame_or_a_duplicate_probe(
) -> TestResult {
    let pool = Pool::new(128 * 1024)?;
    let mut source = guard(&pool, 0)?;
    deliver(&mut source, frame(1, 0, true)?, 0)?;
    assert!(source.advance(1000)?);
    assert!(matches!(
        source.plan(
            frame(1, 0, true)?,
            ng_proto_iec61850::goose::supervision::Reception {
                received_at_ms: 1001,
                processed_at_ms: 1001
            }
        )?,
        Outcome::Ignored(Ignored::Duplicate)
    ));
    assert!(matches!(
        source.plan(
            frame(1, 0, false)?,
            ng_proto_iec61850::goose::supervision::Reception {
                received_at_ms: 1002,
                processed_at_ms: 1002
            }
        )?,
        Outcome::Probing {
            confirmations: 1,
            required: 2
        }
    ));
    let candidate_charge = pool.used_bytes();
    assert!(matches!(
        source.plan(
            frame(1, 0, false)?,
            ng_proto_iec61850::goose::supervision::Reception {
                received_at_ms: 1200,
                processed_at_ms: 1200
            }
        )?,
        Outcome::Ignored(Ignored::Duplicate)
    ));
    assert_eq!(pool.used_bytes(), candidate_charge);
    assert_eq!(source.next_deadline_ms(), Some(2002));
    assert_eq!(source.source_epoch(), 1);
    assert_eq!(
        deliver(&mut source, frame(1, 1, false)?, 1201)?.source_epoch,
        2
    );
    assert_eq!(source.status(), Status::Active);
    Ok(())
}

#[test]
fn a_decreased_state_after_timeout_is_requalified_instead_of_labelled_an_attack() -> TestResult {
    let pool = Pool::new(128 * 1024)?;
    let mut source = guard(&pool, 0)?;
    deliver(&mut source, frame(99, 7, true)?, 0)?;
    assert!(matches!(
        source.plan(
            frame(1, 0, false)?,
            ng_proto_iec61850::goose::supervision::Reception {
                received_at_ms: 1000,
                processed_at_ms: 1000
            }
        )?,
        Outcome::Probing {
            confirmations: 1,
            required: 2
        }
    ));
    assert_eq!(source.source_epoch(), 1);
    assert_eq!(
        deliver(&mut source, frame(1, 1, false)?, 1001)?.source_epoch,
        2
    );
    assert_eq!(source.baseline().ok_or("no baseline")?.pdu.state_number, 1);
    Ok(())
}

#[test]
fn conflicting_probe_restarts_confirmation_and_expiration_releases_only_its_lease() -> TestResult {
    let pool = Pool::new(128 * 1024)?;
    let mut source = guard(&pool, 0)?;
    deliver(&mut source, frame(1, 0, true)?, 0)?;
    let baseline_charge = pool.used_bytes();
    assert!(matches!(
        source.plan(
            frame(2, 0, false)?,
            ng_proto_iec61850::goose::supervision::Reception {
                received_at_ms: 1000,
                processed_at_ms: 1000
            }
        )?,
        Outcome::Probing {
            confirmations: 1,
            required: 2
        }
    ));
    let two_charges = pool.used_bytes();
    assert!(two_charges > baseline_charge);
    assert!(matches!(
        source.plan(
            frame(2, 1, true)?,
            ng_proto_iec61850::goose::supervision::Reception {
                received_at_ms: 1001,
                processed_at_ms: 1001
            }
        )?,
        Outcome::Probing {
            confirmations: 1,
            required: 2
        }
    ));
    assert_eq!(pool.used_bytes(), two_charges);
    assert_eq!(source.next_deadline_ms(), Some(2001));
    assert!(!source.advance(2001)?);
    assert_eq!(source.status(), Status::Expired);
    assert_eq!(pool.used_bytes(), baseline_charge);
    drop(source);
    assert_eq!(pool.used_bytes(), 0);
    Ok(())
}

#[test]
fn dropped_delivery_keeps_the_last_baseline_and_old_receipts_never_seal_a_reused_epoch(
) -> TestResult {
    let pool = Pool::new(128 * 1024)?;
    let mut source = guard(&pool, 0)?;
    deliver(&mut source, frame(1, 0, true)?, 0)?;
    let baseline_charge = pool.used_bytes();
    let Outcome::Plan(plan) = source.plan(
        frame(2, 0, false)?,
        ng_proto_iec61850::goose::supervision::Reception {
            received_at_ms: 1,
            processed_at_ms: 1,
        },
    )?
    else {
        return Err("new state missing".into());
    };
    let retired_window = plan.window();
    assert!(pool.used_bytes() > baseline_charge);
    drop(plan);
    assert!(pool.used_bytes() > baseline_charge);
    source
        .resume_delivery(2)?
        .ok_or("retained delivery missing")?
        .discard();
    assert_eq!(pool.used_bytes(), baseline_charge);
    assert_eq!(source.source_epoch(), 1);
    assert_eq!(source.status(), Status::Recovering);
    assert!(matches!(
        source.plan(
            frame(2, 1, false)?,
            ng_proto_iec61850::goose::supervision::Reception {
                received_at_ms: 2,
                processed_at_ms: 2
            }
        )?,
        Outcome::Probing {
            confirmations: 1,
            required: 2
        }
    ));
    let Outcome::Plan(plan) = source.plan(
        frame(2, 2, false)?,
        ng_proto_iec61850::goose::supervision::Reception {
            received_at_ms: 3,
            processed_at_ms: 3,
        },
    )?
    else {
        return Err("new recovery missing".into());
    };
    let current_window = plan.window();
    assert_ne!(
        current_window.delivery_attempt,
        retired_window.delivery_attempt
    );
    assert_eq!(
        plan.commit(
            Admission {
                window: retired_window,
                admitted_at_ms: 3
            },
            3
        ),
        Err(ProtocolError::InvalidValue(
            "GOOSE complete delivery receipt"
        ))
    );
    assert_eq!(source.source_epoch(), 1);
    assert_eq!(
        source.invalidation(),
        Some(Invalidation::IncompleteDelivery)
    );
    assert!(pool.used_bytes() > baseline_charge);
    source
        .resume_delivery(4)?
        .ok_or("unresolved invalid receipt missing")?
        .discard();
    assert_eq!(pool.used_bytes(), baseline_charge);
    Ok(())
}

#[test]
fn deadline_is_exclusive_and_a_valid_early_admission_that_finishes_late_expires() -> TestResult {
    for admitted_at_ms in [999, 1000] {
        let pool = Pool::new(128 * 1024)?;
        let mut source = guard(&pool, 0)?;
        let Outcome::Plan(plan) = source.plan(
            frame(1, 0, true)?,
            ng_proto_iec61850::goose::supervision::Reception {
                received_at_ms: 0,
                processed_at_ms: 0,
            },
        )?
        else {
            return Err("initial plan missing".into());
        };
        let window = plan.window();
        let result = plan.commit(
            Admission {
                window,
                admitted_at_ms,
            },
            1000,
        );
        if admitted_at_ms == 999 {
            assert_eq!(
                result?,
                Commit {
                    source_epoch: 1,
                    status: Status::Expired
                }
            );
            assert_eq!(source.status(), Status::Expired);
            assert!(source.baseline().is_some());
        } else {
            assert_eq!(
                result,
                Err(ProtocolError::InvalidValue(
                    "GOOSE complete delivery receipt"
                ))
            );
            assert_eq!(source.source_epoch(), 0);
            assert!(source.baseline().is_none());
            assert!(pool.used_bytes() > 0);
            assert!(source.advance(1000)?);
            assert_eq!(pool.used_bytes(), 0);
        }
    }
    Ok(())
}

#[test]
fn a_forgotten_waiter_keeps_candidate_storage_in_the_owner_until_disposition() -> TestResult {
    let pool = Pool::new(128 * 1024)?;
    let mut source = guard(&pool, 0)?;
    let Outcome::Plan(plan) = source.plan(
        frame(1, 0, true)?,
        ng_proto_iec61850::goose::supervision::Reception {
            received_at_ms: 0,
            processed_at_ms: 0,
        },
    )?
    else {
        return Err("initial plan missing".into());
    };
    let window = plan.window();
    mem::forget(plan);
    let owned_charge = pool.used_bytes();
    assert!(owned_charge > 0);
    assert_eq!(source.retained_bytes(), owned_charge);
    assert_eq!(source.status(), Status::Recovering);
    assert!(source.baseline().is_none());
    let plan = source
        .resume_delivery(1)?
        .ok_or("original delivery missing")?;
    assert_eq!(plan.window(), window);
    assert_eq!(pool.used_bytes(), owned_charge);
    complete(plan, 1)?;
    drop(source);
    assert_eq!(pool.used_bytes(), 0);
    Ok(())
}

#[test]
fn shared_pool_refusal_retires_only_the_affected_delivery_and_preserves_other_owners() -> TestResult
{
    let sizing = Pool::new(128 * 1024)?;
    let mut source = guard(&sizing, 0)?;
    deliver(&mut source, frame(1, 0, true)?, 0)?;
    let one_charge = sizing.used_bytes();
    drop(source);
    let pool = Pool::new(one_charge)?;
    let mut real = guard(&pool, 0)?;
    let mut other_domain = guard(&pool, 0x8000)?;
    deliver(&mut real, frame(1, 0, true)?, 0)?;
    let mut packet = frame(1, 0, true)?;
    packet.header.reserved_one = 0x8000;
    assert!(matches!(
        other_domain.plan(
            packet,
            ng_proto_iec61850::goose::supervision::Reception {
                received_at_ms: 0,
                processed_at_ms: 0
            }
        ),
        Err(ProtocolError::LimitExceeded {
            resource: "ASN.1 retained storage pool bytes",
            ..
        })
    ));
    assert_eq!(pool.used_bytes(), one_charge);
    assert_eq!(other_domain.invalidation(), Some(Invalidation::Retention));
    assert_eq!(real.status(), Status::Active);
    assert_eq!(real.source_epoch(), 1);
    assert_eq!(deliver(&mut real, frame(1, 1, true)?, 1)?.source_epoch, 1);
    assert_eq!(pool.used_bytes(), one_charge);
    drop(other_domain);
    assert_eq!(pool.used_bytes(), one_charge);
    drop(real);
    assert_eq!(pool.used_bytes(), 0);
    Ok(())
}

#[test]
fn wrap_late_and_backwards_clock_preserve_the_delivered_generation() -> TestResult {
    let pool = Pool::new(128 * 1024)?;
    let mut source = guard(&pool, 0)?;
    deliver(&mut source, frame(u32::MAX, u32::MAX, true)?, 10)?;
    deliver(&mut source, frame(u32::MAX, 1, true)?, 11)?;
    deliver(&mut source, frame(1, 0, false)?, 12)?;
    assert_eq!(source.source_epoch(), 1);
    assert!(matches!(
        source.plan(
            frame(u32::MAX, 1, true)?,
            ng_proto_iec61850::goose::supervision::Reception {
                received_at_ms: 13,
                processed_at_ms: 13
            }
        )?,
        Outcome::Ignored(Ignored::LateOrAmbiguous)
    ));
    assert!(matches!(
        source.plan(
            frame(1, 1, false)?,
            ng_proto_iec61850::goose::supervision::Reception {
                received_at_ms: 12,
                processed_at_ms: 12
            }
        ),
        Err(ProtocolError::NonMonotonicTime)
    ));
    assert_eq!(source.status(), Status::Active);
    assert_eq!(source.next_deadline_ms(), Some(1012));
    assert_eq!(
        source.baseline().ok_or("no baseline")?.pdu.members[3],
        Data::Boolean(false)
    );
    Ok(())
}

#[test]
fn receipts_from_another_scope_model_capture_or_source_are_rejected_even_with_equal_counters(
) -> TestResult {
    let pool = Pool::new(128 * 1024)?;
    let mut original = guard(&pool, 0)?;
    let Outcome::Plan(plan) = original.plan(
        frame(1, 0, true)?,
        ng_proto_iec61850::goose::supervision::Reception {
            received_at_ms: 0,
            processed_at_ms: 0,
        },
    )?
    else {
        return Err("original plan missing".into());
    };
    let window = plan.window();
    plan.discard();
    for changed in 0..4 {
        let mut identity = window.binding;
        match changed {
            0 => identity.scope += 1,
            1 => identity.model_generation += 1,
            2 => identity.capture_generation += 1,
            3 => identity.source_index += 1,
            _ => return Err("unknown source fence case".into()),
        }
        let mut replacement = guard_bound(&pool, 0, identity)?;
        let Outcome::Plan(plan) = replacement.plan(
            frame(1, 0, true)?,
            ng_proto_iec61850::goose::supervision::Reception {
                received_at_ms: 0,
                processed_at_ms: 0,
            },
        )?
        else {
            return Err("replacement plan missing".into());
        };
        assert_eq!(plan.window().source_epoch, window.source_epoch);
        assert_eq!(plan.window().delivery_attempt, window.delivery_attempt);
        assert_eq!(
            plan.commit(
                Admission {
                    window,
                    admitted_at_ms: 0
                },
                0
            ),
            Err(ProtocolError::InvalidValue(
                "GOOSE complete delivery receipt"
            ))
        );
        assert_eq!(replacement.source_epoch(), 0);
        assert!(replacement.baseline().is_none());
        drop(replacement);
        assert_eq!(pool.used_bytes(), 0);
    }
    Ok(())
}

#[test]
fn pending_input_loss_cannot_be_hidden_by_an_eventually_successful_original_receipt() -> TestResult
{
    let pool = Pool::new(128 * 1024)?;
    let mut source = guard(&pool, 0)?;
    let Outcome::Plan(plan) = source.plan(
        frame(1, 0, true)?,
        ng_proto_iec61850::goose::supervision::Reception {
            received_at_ms: 0,
            processed_at_ms: 0,
        },
    )?
    else {
        return Err("initial plan missing".into());
    };
    let window = plan.window();
    drop(plan);
    assert!(matches!(
        source.plan(
            frame(2, 0, false)?,
            ng_proto_iec61850::goose::supervision::Reception {
                received_at_ms: 1,
                processed_at_ms: 1
            }
        )?,
        Outcome::Ignored(Ignored::PendingDelivery)
    ));
    let plan = source
        .resume_delivery(2)?
        .ok_or("retained delivery missing")?;
    assert_eq!(plan.window(), window);
    assert_eq!(complete(plan, 2)?.status, Status::Recovering);
    assert_eq!(source.invalidation(), Some(Invalidation::Overload));
    assert_eq!(source.baseline().ok_or("no baseline")?.pdu.state_number, 1);
    assert!(matches!(
        source.plan(
            frame(2, 1, false)?,
            ng_proto_iec61850::goose::supervision::Reception {
                received_at_ms: 3,
                processed_at_ms: 3
            }
        )?,
        Outcome::Probing {
            confirmations: 1,
            required: 2
        }
    ));
    assert_eq!(
        deliver(&mut source, frame(2, 2, false)?, 4)?.source_epoch,
        2
    );
    assert_eq!(source.status(), Status::Active);
    Ok(())
}

#[test]
fn unresolved_delivery_deadline_releases_its_payload_and_never_reuses_the_allocated_epoch(
) -> TestResult {
    let pool = Pool::new(128 * 1024)?;
    let mut source = guard(&pool, 0)?;
    let Outcome::Plan(plan) = source.plan(
        frame(1, 0, true)?,
        ng_proto_iec61850::goose::supervision::Reception {
            received_at_ms: 0,
            processed_at_ms: 0,
        },
    )?
    else {
        return Err("initial plan missing".into());
    };
    let window = plan.window();
    drop(plan);
    assert_eq!(source.next_deadline_ms(), Some(window.deadline_ms));
    assert!(source.advance(window.deadline_ms)?);
    assert_eq!(pool.used_bytes(), 0);
    assert_eq!(source.source_epoch(), 0);
    assert!(source.resume_delivery(1000)?.is_none());
    assert!(matches!(
        source.plan(
            frame(1, 0, true)?,
            ng_proto_iec61850::goose::supervision::Reception {
                received_at_ms: 1001,
                processed_at_ms: 1001
            }
        )?,
        Outcome::Probing {
            confirmations: 1,
            required: 2
        }
    ));
    let Outcome::Plan(plan) = source.plan(
        frame(1, 1, true)?,
        ng_proto_iec61850::goose::supervision::Reception {
            received_at_ms: 1002,
            processed_at_ms: 1002,
        },
    )?
    else {
        return Err("new epoch plan missing".into());
    };
    assert_eq!(plan.window().source_epoch, window.source_epoch + 1);
    assert_eq!(complete(plan, 1002)?.source_epoch, 2);
    Ok(())
}

#[test]
fn invalid_tal_cannot_invalidate_a_live_payload_or_mark_pending_input_loss() -> TestResult {
    let pool = Pool::new(128 * 1024)?;
    let mut source = guard(&pool, 0)?;
    deliver(&mut source, frame(1, 0, true)?, 0)?;
    let charge = pool.used_bytes();
    for changed_state in [false, true] {
        let mut invalid = frame(if changed_state { 2 } else { 1 }, 1, false)?;
        invalid.pdu.time_allowed_to_live = 5001;
        assert!(matches!(
            source.plan(
                invalid,
                ng_proto_iec61850::goose::supervision::Reception {
                    received_at_ms: 1,
                    processed_at_ms: 1
                }
            )?,
            Outcome::Ignored(Ignored::InvalidObservation)
        ));
        assert_eq!(source.status(), Status::Active);
        assert_eq!(source.invalidation(), None);
        assert_eq!(source.next_deadline_ms(), Some(1000));
        assert_eq!(pool.used_bytes(), charge);
    }
    let Outcome::Plan(plan) = source.plan(
        frame(2, 0, false)?,
        ng_proto_iec61850::goose::supervision::Reception {
            received_at_ms: 2,
            processed_at_ms: 2,
        },
    )?
    else {
        return Err("new plan missing".into());
    };
    let window = plan.window();
    drop(plan);
    let pending_charge = pool.used_bytes();
    let mut invalid = frame(3, 0, true)?;
    invalid.pdu.time_allowed_to_live = 5001;
    assert!(matches!(
        source.plan(
            invalid,
            ng_proto_iec61850::goose::supervision::Reception {
                received_at_ms: 3,
                processed_at_ms: 3
            }
        )?,
        Outcome::Ignored(Ignored::InvalidObservation)
    ));
    assert_eq!(
        source.invalidation(),
        Some(Invalidation::IncompleteDelivery)
    );
    assert_eq!(pool.used_bytes(), pending_charge);
    let plan = source
        .resume_delivery(4)?
        .ok_or("original delivery missing")?;
    assert_eq!(plan.window(), window);
    assert_eq!(complete(plan, 4)?.status, Status::Active);
    assert_eq!(source.baseline().ok_or("no baseline")?.pdu.state_number, 2);
    Ok(())
}

#[test]
fn continually_changing_complete_states_recover_with_the_latest_values_under_two_frame_storage(
) -> TestResult {
    let sizing = Pool::new(128 * 1024)?;
    let mut source = guard(&sizing, 0)?;
    deliver(&mut source, frame(1, 0, true)?, 0)?;
    let one_charge = sizing.used_bytes();
    drop(source);
    let pool = Pool::new(one_charge * 2)?;
    let mut source = guard(&pool, 0)?;
    deliver(&mut source, frame(1, 0, true)?, 0)?;
    assert!(source.advance(1000)?);
    assert!(matches!(
        source.plan(
            frame(2, 0, false)?,
            ng_proto_iec61850::goose::supervision::Reception {
                received_at_ms: 1001,
                processed_at_ms: 1001
            }
        )?,
        Outcome::Probing {
            confirmations: 1,
            required: 2
        }
    ));
    assert_eq!(pool.used_bytes(), one_charge * 2);
    let Outcome::Plan(plan) = source.plan(
        frame(3, 0, true)?,
        ng_proto_iec61850::goose::supervision::Reception {
            received_at_ms: 1002,
            processed_at_ms: 1002,
        },
    )?
    else {
        return Err("forward states cannot recover".into());
    };
    assert_eq!(plan.frame()?.pdu.state_number, 3);
    assert_eq!(plan.frame()?.pdu.members[3], Data::Boolean(true));
    assert_eq!(plan.window().source_epoch, 2);
    assert_eq!(pool.used_bytes(), one_charge * 2);
    assert_eq!(complete(plan, 1002)?.status, Status::Active);
    assert_eq!(pool.used_bytes(), one_charge);
    assert_eq!(
        source
            .baseline()
            .ok_or("no current baseline")?
            .pdu
            .state_number,
        3
    );
    Ok(())
}

/// Explicit test catalog policy, independent of frame and retention allowances.
fn binding_limits() -> ng_proto_iec61850::goose::binding::Limits {
    ng_proto_iec61850::goose::binding::Limits {
        max_depth: 64,
        max_nodes: 65_536,
        max_bytes: 8 * 1024 * 1024,
    }
}
