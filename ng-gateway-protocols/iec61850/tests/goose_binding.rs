use ng_proto_iec61850::{
    asn1::{
        self,
        retention::{Budget as RetentionBudget, Limits as RetentionLimits},
        BitStringValue, DecodeBudget,
    },
    goose::{
        binding::{Binding, Declaration, Rejection, StateConsistency},
        supervision::{Observation, Policy, Supervisor},
        wire::{self, EthernetHeader, Header, Vlan},
    },
    mms::{data::Data, model::Shape},
};
use std::{borrow::Cow, error::Error, sync::Arc};

/// Large array cardinalities stay compact while all complete type nodes are counted.
#[test]
fn owned_catalog_enforces_cumulative_nodes_depth_and_exact_byte_boundary() -> TestResult {
    let members: Arc<[Shape]> = Arc::from([
        Shape::Boolean,
        Shape::Bits(13),
        Shape::Utc,
        Shape::Array {
            count: 65_536,
            element: Box::new(Shape::Array {
                count: 65_536,
                element: Box::new(Shape::Boolean),
            }),
        },
    ]);
    let limits = ng_proto_iec61850::goose::binding::Limits {
        max_depth: 2,
        max_nodes: 6,
        ..binding_limits()
    };
    let admitted = Binding::new(declaration(&members), limits)?;
    assert!(Arc::ptr_eq(&members, &admitted.declaration().members));
    let exact = admitted.retained_bytes();
    for (policy, resource) in [
        (
            ng_proto_iec61850::goose::binding::Limits {
                max_nodes: 5,
                ..limits
            },
            "GOOSE catalog type nodes",
        ),
        (
            ng_proto_iec61850::goose::binding::Limits {
                max_depth: 1,
                ..limits
            },
            "GOOSE catalog type depth",
        ),
        (
            ng_proto_iec61850::goose::binding::Limits {
                max_bytes: exact - 1,
                ..limits
            },
            "GOOSE catalog bytes",
        ),
    ] {
        assert!(matches!(Binding::new(declaration(&members), policy),
            Err(ng_proto_iec61850::error::ProtocolError::LimitExceeded { resource: actual, .. }) if actual == resource));
    }
    assert!(Binding::new(
        declaration(&members),
        ng_proto_iec61850::goose::binding::Limits {
            max_bytes: exact,
            ..limits
        }
    )
    .is_ok());
    Ok(())
}

/// Unused vector capacity remains a real retained allocation, even with one field.
#[test]
fn owned_catalog_charges_reserved_structure_capacity_and_validates_anonymous_slots() -> TestResult {
    let small = vec![(None, Shape::Boolean)];
    let members: Arc<[Shape]> = Arc::from([
        Shape::Boolean,
        Shape::Bits(13),
        Shape::Utc,
        Shape::Structure(small),
    ]);
    let small_bytes = Binding::new(declaration(&members), binding_limits())?.retained_bytes();
    let named: Arc<[Shape]> = Arc::from([
        Shape::Boolean,
        Shape::Bits(13),
        Shape::Utc,
        Shape::Structure(vec![(Some(Arc::from("field")), Shape::Boolean)]),
    ]);
    // Named validation must admit its minimum table before allocating it;
    // the equivalent anonymous catalog has no name-table allocation.
    let tight = ng_proto_iec61850::goose::binding::Limits {
        max_bytes: small_bytes + 100,
        ..binding_limits()
    };
    assert!(Binding::new(declaration(&members), tight).is_ok());
    assert!(matches!(
        Binding::new(declaration(&named), tight),
        Err(ng_proto_iec61850::error::ProtocolError::LimitExceeded {
            resource: "GOOSE catalog bytes",
            ..
        })
    ));
    let mut large = Vec::with_capacity(1024);
    large.push((None, Shape::Boolean));
    let members: Arc<[Shape]> = Arc::from([
        Shape::Boolean,
        Shape::Bits(13),
        Shape::Utc,
        Shape::Structure(large),
    ]);
    assert!(matches!(
        Binding::new(
            declaration(&members),
            ng_proto_iec61850::goose::binding::Limits {
                max_bytes: small_bytes + 1024,
                ..binding_limits()
            }
        ),
        Err(ng_proto_iec61850::error::ProtocolError::LimitExceeded {
            resource: "GOOSE catalog bytes",
            ..
        })
    ));
    for (fields, valid) in [
        (
            vec![
                (Some(Arc::from("same")), Shape::Boolean),
                (Some(Arc::from("same")), Shape::Unsigned(8)),
            ],
            false,
        ),
        (
            vec![(None, Shape::Boolean), (None, Shape::Unsigned(8))],
            true,
        ),
        (
            vec![(Some(Arc::from("invalid\u{0}name")), Shape::Boolean)],
            false,
        ),
    ] {
        let members: Arc<[Shape]> = Arc::from([
            Shape::Boolean,
            Shape::Bits(13),
            Shape::Utc,
            Shape::Structure(fields),
        ]);
        let result = Binding::new(declaration(&members), binding_limits());
        if valid {
            assert!(result.is_ok());
        } else {
            assert!(matches!(
                result,
                Err(ng_proto_iec61850::error::ProtocolError::InvalidSchema {
                    layer: "GOOSE complete catalog",
                    ..
                })
            ));
        }
    }
    Ok(())
}

#[test]
fn same_state_requires_unchanged_abstract_payload_and_state_change_time() -> TestResult {
    let bytes = captured("vlan_zero")?;
    let mut budget = DecodeBudget::new(asn1::Limits::default())?;
    let baseline = wire::Envelope::parse(
        &bytes,
        bytes.len(),
        (wire::Limits::default()).max_frame_bytes,
    )
    .and_then(|envelope| envelope.decode(wire::Limits::default(), &mut budget))?;
    let members: Arc<[Shape]> =
        Arc::from([Shape::Boolean, Shape::Bits(13), Shape::Utc, Shape::Boolean]);
    let binding = Binding::new(declaration(&members), binding_limits())?;
    let matched = binding
        .match_frame(&baseline)
        .map_err(|error| format!("baseline {error:?}"))?;
    for (case, expected) in [
        (0, StateConsistency::Consistent),
        (1, StateConsistency::Conflict),
        (2, StateConsistency::Conflict),
        (3, StateConsistency::DifferentState),
        (4, StateConsistency::Consistent),
    ] {
        let mut budget = DecodeBudget::new(asn1::Limits::default())?;
        let mut current = wire::Envelope::parse(
            &bytes,
            bytes.len(),
            (wire::Limits::default()).max_frame_bytes,
        )
        .and_then(|envelope| envelope.decode(wire::Limits::default(), &mut budget))?;
        current.pdu.sequence_number = 3;
        current.pdu.time_allowed_to_live = 3000;
        match case {
            0 => {}
            1 => current.pdu.members[3] = Data::Boolean(false),
            2 => current.pdu.timestamp[3] ^= 1,
            3 => {
                current.pdu.state_number = 2;
                current.pdu.members[3] = Data::Boolean(false);
            }
            4 => {
                current.pdu.members[1] =
                    Data::BitString(BitStringValue::new(Cow::Owned(vec![0, 0x17]), 3)?)
            }
            _ => return Err("unexpected payload case".into()),
        }
        let current = binding
            .match_frame(&current)
            .map_err(|error| format!("frame {error:?}"))?;
        assert_eq!(current.compare_state(&matched)?, expected);
    }
    Ok(())
}

type TestResult = Result<(), Box<dyn Error>>;

#[test]
fn retained_complete_frame_can_validate_retransmission_after_original_capture_is_gone() -> TestResult
{
    let retained = {
        let mut bytes = captured("vlan_zero")?;
        let mut decode = DecodeBudget::new(asn1::Limits::default())?;
        let frame = wire::Envelope::parse(
            &bytes,
            bytes.len(),
            (wire::Limits::default()).max_frame_bytes,
        )
        .and_then(|envelope| envelope.decode(wire::Limits::default(), &mut decode))?;
        let mut budget = RetentionBudget::new(RetentionLimits {
            max_depth: 16,
            max_nodes: 4096,
            max_bytes: 64 * 1024,
        })?;
        let retained = frame.retain(&mut budget)?;
        bytes.fill(0);
        retained
    };
    let members: Arc<[Shape]> =
        Arc::from([Shape::Boolean, Shape::Bits(13), Shape::Utc, Shape::Boolean]);
    let binding = Binding::new(declaration(&members), binding_limits())?;
    let old = binding
        .match_frame(&retained)
        .map_err(|reason| format!("retained mismatch {reason:?}"))?;
    let bytes = captured("vlan_zero")?;
    let mut decode = DecodeBudget::new(asn1::Limits::default())?;
    let mut frame = wire::Envelope::parse(
        &bytes,
        bytes.len(),
        (wire::Limits::default()).max_frame_bytes,
    )
    .and_then(|envelope| envelope.decode(wire::Limits::default(), &mut decode))?;
    frame.pdu.sequence_number = 2;
    let new = binding
        .match_frame(&frame)
        .map_err(|reason| format!("new mismatch {reason:?}"))?;
    assert_eq!(new.compare_state(&old)?, StateConsistency::Consistent);
    frame.pdu.members[3] = Data::Boolean(false);
    let changed = binding
        .match_frame(&frame)
        .map_err(|reason| format!("changed mismatch {reason:?}"))?;
    assert_eq!(changed.compare_state(&old)?, StateConsistency::Conflict);
    Ok(())
}

fn captured(label: &str) -> Result<Vec<u8>, Box<dyn Error>> {
    let prefix = format!("{label}=");
    let line = include_str!("fixtures/goose_peer_vectors.txt")
        .lines()
        .find_map(|line| line.strip_prefix(&prefix))
        .ok_or("missing independent frame")?;
    Ok((0..line.len())
        .step_by(2)
        .map(|offset| u8::from_str_radix(&line[offset..offset + 2], 16))
        .collect::<Result<Vec<_>, _>>()?)
}

fn declaration(members: &Arc<[Shape]>) -> Declaration {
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
            reserved_one: 0,
            reserved_two: 0,
        },
        control_block_reference: "FixtureLD/LLN0$GO$events".into(),
        data_set_reference: "FixtureLD/LLN0$values".into(),
        goose_id: Some("fixture-events".into()),
        configuration_revision: 42,
        pdu_flag: false,
        members: Arc::clone(members),
    }
}

#[test]
fn exact_binding_preserves_quality_test_source_time_and_repeated_slots() -> TestResult {
    let bytes = captured("vlan_zero")?;
    let mut budget = DecodeBudget::new(asn1::Limits::default())?;
    let frame = wire::Envelope::parse(
        &bytes,
        bytes.len(),
        (wire::Limits::default()).max_frame_bytes,
    )
    .and_then(|envelope| envelope.decode(wire::Limits::default(), &mut budget))?;
    let members: Arc<[Shape]> =
        Arc::from([Shape::Boolean, Shape::Bits(13), Shape::Utc, Shape::Boolean]);
    let binding = Binding::new(declaration(&members), binding_limits())?;
    let matched = binding
        .match_frame(&frame)
        .map_err(|error| format!("unexpected rejection {error:?}"))?;
    assert_eq!(matched.members().len(), 4);
    let Data::BitString(quality) = &matched.members()[1] else {
        return Err("wrong q choice".into());
    };
    assert_eq!(quality.as_bits()?.bytes(), [0, 0x10]);
    assert_eq!(
        matched.members()[2],
        Data::UtcTime([0, 0, 0, 2, 0x12, 0x34, 0x56, 0x9f])
    );
    assert_ne!(
        matched.frame().pdu.timestamp,
        [0, 0, 0, 2, 0x12, 0x34, 0x56, 0x9f]
    );
    assert_eq!(matched.members()[0], matched.members()[3]);
    Ok(())
}

#[test]
fn identity_fields_and_default_flags_cannot_be_normalized_or_ignored() -> TestResult {
    let bytes = captured("vlan_zero")?;
    let members: Arc<[Shape]> =
        Arc::from([Shape::Boolean, Shape::Bits(13), Shape::Utc, Shape::Boolean]);
    let binding = Binding::new(declaration(&members), binding_limits())?;
    for altered in 0..8 {
        let mut budget = DecodeBudget::new(asn1::Limits::default())?;
        let mut frame = wire::Envelope::parse(
            &bytes,
            bytes.len(),
            (wire::Limits::default()).max_frame_bytes,
        )
        .and_then(|envelope| envelope.decode(wire::Limits::default(), &mut budget))?;
        match altered {
            0 => frame.ethernet.source[5] ^= 1,
            1 => frame.ethernet.destination[5] ^= 1,
            2 => frame.ethernet.vlan = Vlan::Untagged,
            3 => {
                frame.ethernet.vlan = Vlan::Tagged {
                    identifier: 0,
                    priority: 4,
                    drop_eligible: false,
                }
            }
            4 => frame.header.app_id = 0x1001,
            5 => frame.pdu.control_block_reference = "FixtureLD/LLN0$GO$other".into(),
            6 => frame.pdu.data_set_reference = "FixtureLD/LLN0$other".into(),
            7 => frame.pdu.goose_id = None,
            _ => return Err("unexpected identity case".into()),
        }
        assert!(matches!(
            binding.match_frame(&frame),
            Err(Rejection::Identity)
        ));
    }
    let mut budget = DecodeBudget::new(asn1::Limits::default())?;
    let mut frame = wire::Envelope::parse(
        &bytes,
        bytes.len(),
        (wire::Limits::default()).max_frame_bytes,
    )
    .and_then(|envelope| envelope.decode(wire::Limits::default(), &mut budget))?;
    frame.pdu.flag = None;
    frame.pdu.needs_commissioning = None;
    assert!(binding.match_frame(&frame).is_ok());
    frame.header.reserved_one = 0x8000;
    assert!(matches!(binding.match_frame(&frame), Err(Rejection::Flags)));
    frame.header.reserved_one = 0;
    frame.pdu.flag = Some(true);
    assert!(matches!(binding.match_frame(&frame), Err(Rejection::Flags)));
    Ok(())
}

#[test]
fn commission_revision_and_every_member_reject_before_a_timer_can_be_renewed() -> TestResult {
    let bytes = captured("vlan_zero")?;
    let members: Arc<[Shape]> =
        Arc::from([Shape::Boolean, Shape::Bits(13), Shape::Utc, Shape::Boolean]);
    let binding = Binding::new(declaration(&members), binding_limits())?;
    let mut budget = DecodeBudget::new(asn1::Limits::default())?;
    let mut frame = wire::Envelope::parse(
        &bytes,
        bytes.len(),
        (wire::Limits::default()).max_frame_bytes,
    )
    .and_then(|envelope| envelope.decode(wire::Limits::default(), &mut budget))?;
    assert!(binding.match_frame(&frame).is_ok());
    let mut supervisor = Supervisor::new(Policy {
        tal_multiplier: 1,
        offset_ms: 0,
        max_tal_ms: 5000,
    })?;
    supervisor.observe(
        Observation {
            state_number: 1,
            sequence_number: 0,
            time_allowed_to_live: 1000,
        },
        ng_proto_iec61850::goose::supervision::Reception {
            received_at_ms: 0,
            processed_at_ms: 0,
        },
    )?;
    for (altered, expected) in [
        (0, Rejection::Commissioning),
        (1, Rejection::ConfigurationRevision),
        (2, Rejection::CounterOrTal),
        (3, Rejection::CounterOrTal),
        (4, Rejection::Members),
        (5, Rejection::Members),
    ] {
        let mut budget = DecodeBudget::new(asn1::Limits::default())?;
        let mut other = wire::Envelope::parse(
            &bytes,
            bytes.len(),
            (wire::Limits::default()).max_frame_bytes,
        )
        .and_then(|envelope| envelope.decode(wire::Limits::default(), &mut budget))?;
        match altered {
            0 => other.pdu.needs_commissioning = Some(true),
            1 => other.pdu.configuration_revision = 43,
            2 => other.pdu.state_number = 0,
            3 => other.pdu.time_allowed_to_live = 0,
            4 => {
                other.pdu.members.pop().ok_or("missing member")?;
            }
            5 => other.pdu.members[3] = Data::Unsigned(1),
            _ => return Err("unexpected member case".into()),
        }
        assert!(matches!(binding.match_frame(&other),Err(reason) if reason==expected));
    }
    assert!(supervisor.advance(1000)?);
    frame.pdu.sequence_number = 1;
    frame.pdu.members[3] = Data::Unsigned(1);
    assert!(matches!(
        binding.match_frame(&frame),
        Err(Rejection::Members)
    ));
    assert!(supervisor.is_stale());
    assert_eq!(supervisor.deadline_ms(), Some(1000));
    Ok(())
}

#[test]
fn raw_flag_pattern_matching_does_not_conflate_header_pdu_or_member_test() -> TestResult {
    let bytes = captured("simulation")?;
    let mut budget = DecodeBudget::new(asn1::Limits::default())?;
    let mut frame = wire::Envelope::parse(
        &bytes,
        bytes.len(),
        (wire::Limits::default()).max_frame_bytes,
    )
    .and_then(|envelope| envelope.decode(wire::Limits::default(), &mut budget))?;
    let members: Arc<[Shape]> =
        Arc::from([Shape::Boolean, Shape::Bits(13), Shape::Utc, Shape::Boolean]);
    let mut expected = declaration(&members);
    expected.ethernet.vlan = Vlan::Tagged {
        identifier: 1,
        priority: 5,
        drop_eligible: false,
    };
    // The independent publisher sets tag 7 but leaves Reserved1 at zero.
    // This is an observed raw pattern; it does not establish a simulation profile.
    expected.pdu_flag = true;
    let binding = Binding::new(expected, binding_limits())?;
    assert_eq!(frame.header.reserved_one, 0);
    assert!(binding.match_frame(&frame).is_ok());
    frame.header.reserved_one = 0x8000;
    assert!(matches!(binding.match_frame(&frame), Err(Rejection::Flags)));
    frame.header.reserved_one = 0;
    frame.pdu.flag = Some(false);
    assert!(matches!(binding.match_frame(&frame), Err(Rejection::Flags)));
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

#[test]
fn both_goose_appid_types_are_admitted_and_other_ethertype_bands_reject() -> TestResult {
    let members: Arc<[Shape]> = Arc::from([Shape::Boolean]);
    for app_id in [0, 0x3fff, 0x8000, 0xbfff] {
        let mut expected = declaration(&members);
        expected.header.app_id = app_id;
        Binding::new(expected, binding_limits())?;
    }
    for app_id in [0x4000, 0x7fff, 0xc000, 0xffff] {
        let mut expected = declaration(&members);
        expected.header.app_id = app_id;
        assert!(Binding::new(expected, binding_limits()).is_err());
    }
    let mut expected = declaration(&members);
    expected.ethernet.vlan = Vlan::Tagged {
        identifier: 0,
        priority: 4,
        drop_eligible: true,
    };
    assert!(Binding::new(expected, binding_limits()).is_err());
    Ok(())
}

#[test]
#[ignore = "requires newly built fixed independent publisher vectors"]
fn independent_type1a_publisher_binds_without_normalizing_appid() -> TestResult {
    let path = std::env::var("NG_IEC61850_GOOSE_NETWORK_VECTORS")?;
    let text = std::fs::read_to_string(path)?;
    let hex = text
        .lines()
        .find_map(|line| line.strip_prefix("type1a="))
        .ok_or("missing independent Type1A vector")?;
    let bytes = (0..hex.len())
        .step_by(2)
        .map(|offset| u8::from_str_radix(&hex[offset..offset + 2], 16))
        .collect::<Result<Vec<_>, _>>()?;
    let mut budget = DecodeBudget::new(asn1::Limits::default())?;
    let frame =
        wire::Envelope::parse(&bytes, bytes.len(), wire::Limits::default().max_frame_bytes)?
            .decode(wire::Limits::default(), &mut budget)?;
    assert_eq!(frame.header.app_id, 0x8001);
    let members: Arc<[Shape]> =
        Arc::from([Shape::Boolean, Shape::Bits(13), Shape::Utc, Shape::Boolean]);
    let mut expected = declaration(&members);
    expected.header.app_id = 0x8001;
    let binding = Binding::new(expected, binding_limits())?;
    assert!(binding.match_frame(&frame).is_ok());
    let expected = declaration(&members);
    let normal = Binding::new(expected, binding_limits())?;
    assert!(matches!(
        normal.match_frame(&frame),
        Err(Rejection::Identity)
    ));
    Ok(())
}
