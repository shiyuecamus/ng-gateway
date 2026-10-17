use ng_proto_iec61850::{
    asn1::{self, DecodeBudget},
    ber::{Class, EncodeLimits, LengthForm, Tag, Writer},
    error::ProtocolError,
    goose::wire::{self, Vlan},
    mms::data::Data,
};
use std::{borrow::Cow, error::Error};

type TestResult = Result<(), Box<dyn Error>>;

fn tag(number: u32, constructed: bool) -> Tag {
    Tag::new(Class::Context, constructed, number)
}

/// A test-only schema builder; independent publisher vectors are verified separately.
fn payload(members: u32, flags: bool, go_id: bool) -> Result<Vec<u8>, ProtocolError> {
    let mut writer = Writer::new(EncodeLimits::default())?;
    writer.constructed(
        Tag::new(Class::Application, true, 1),
        LengthForm::Definite,
        |writer| {
            writer.primitive(tag(0, false), b"g")?;
            writer.unsigned_u64(tag(1, false), 1000)?;
            writer.primitive(tag(2, false), b"d")?;
            if go_id {
                writer.primitive(tag(3, false), b"source")?;
            }
            writer.primitive(tag(4, false), &[1, 2, 3, 4, 5, 6, 7, 0x9f])?;
            writer.unsigned_u64(tag(5, false), u64::from(u32::MAX))?;
            writer.unsigned_u64(tag(6, false), 0)?;
            if flags {
                writer.boolean(tag(7, false), false)?;
            }
            writer.unsigned_u64(tag(8, false), 42)?;
            if flags {
                writer.boolean(tag(9, false), true)?;
            }
            writer.unsigned_u64(tag(10, false), u64::from(members))?;
            writer.constructed(tag(11, true), LengthForm::Definite, |writer| {
                for _ in 0..members {
                    writer.boolean(tag(3, false), true)?;
                }
                Ok(())
            })
        },
    )?;
    Ok(writer.finish()?.to_vec())
}

fn ethernet(pdu: &[u8], vlan: Option<u16>) -> Result<Vec<u8>, Box<dyn Error>> {
    let mut frame = vec![1, 12, 205, 1, 0, 1, 2, 3, 4, 5, 6, 7];
    if let Some(tci) = vlan {
        frame.extend_from_slice(&[0x81, 0]);
        frame.extend_from_slice(&tci.to_be_bytes());
    }
    frame.extend_from_slice(&[0x88, 0xb8, 0x10, 0]);
    let length = u16::try_from(8 + pdu.len())?;
    frame.extend_from_slice(&length.to_be_bytes());
    frame.extend_from_slice(&[0x80, 0, 0, 1]);
    frame.extend_from_slice(pdu);
    Ok(frame)
}

#[test]
fn complete_identity_and_ordered_values_preserve_untagged_and_vlan_zero() -> TestResult {
    let pdu = payload(2, true, true)?;
    for (tci, expected) in [
        (None, Vlan::Untagged),
        (
            Some(0),
            Vlan::Tagged {
                identifier: 0,
                priority: 0,
                drop_eligible: false,
            },
        ),
        (
            Some(0xbffe),
            Vlan::Tagged {
                identifier: 4094,
                priority: 5,
                drop_eligible: true,
            },
        ),
    ] {
        let bytes = ethernet(&pdu, tci)?;
        let mut budget = DecodeBudget::new(asn1::Limits::default())?;
        let frame = wire::Envelope::parse(
            &bytes,
            bytes.len(),
            (wire::Limits::default()).max_frame_bytes,
        )
        .and_then(|envelope| envelope.decode(wire::Limits::default(), &mut budget))?;
        assert_eq!(frame.ethernet.destination, [1, 12, 205, 1, 0, 1]);
        assert_eq!(frame.ethernet.source, [2, 3, 4, 5, 6, 7]);
        assert_eq!(frame.ethernet.vlan, expected);
        assert_eq!(frame.header.app_id, 0x1000);
        assert_eq!(frame.header.reserved_one, 0x8000);
        assert_eq!(frame.header.reserved_two, 1);
        assert_eq!(frame.pdu.timestamp, [1, 2, 3, 4, 5, 6, 7, 0x9f]);
        assert_eq!(frame.pdu.state_number, u32::MAX);
        assert_eq!(frame.pdu.sequence_number, 0);
        assert_eq!(frame.pdu.flag, Some(false));
        assert_eq!(frame.pdu.needs_commissioning, Some(true));
        assert_eq!(frame.pdu.goose_id.as_deref(), Some("source"));
        assert!(matches!(
            frame.pdu.control_block_reference,
            Cow::Borrowed("g")
        ));
        assert_eq!(
            frame.pdu.members,
            vec![Data::Boolean(true), Data::Boolean(true)]
        );
        assert_eq!(budget.ber_usage().input_bytes, bytes.len());
    }
    Ok(())
}

#[test]
fn default_flag_absence_and_ethernet_padding_do_not_invent_observed_fields() -> TestResult {
    let pdu = payload(0, false, false)?;
    let mut bytes = ethernet(&pdu, None)?;
    let mut budget = DecodeBudget::new(asn1::Limits::default())?;
    let frame = wire::Envelope::parse(
        &bytes,
        bytes.len(),
        (wire::Limits::default()).max_frame_bytes,
    )
    .and_then(|envelope| envelope.decode(wire::Limits::default(), &mut budget))?;
    assert_eq!(frame.pdu.flag, None);
    assert_eq!(frame.pdu.needs_commissioning, None);
    assert_eq!(frame.pdu.goose_id, None);
    let unpadded = bytes.len();
    if unpadded < 60 {
        bytes.resize(60, 0xaa);
        let mut budget = DecodeBudget::new(asn1::Limits::default())?;
        wire::Envelope::parse(
            &bytes,
            bytes.len(),
            (wire::Limits::default()).max_frame_bytes,
        )
        .and_then(|envelope| envelope.decode(wire::Limits::default(), &mut budget))?;
        assert_eq!(budget.ber_usage().input_bytes, bytes.len());
    }
    bytes.push(0);
    let mut budget = DecodeBudget::new(asn1::Limits::default())?;
    assert!(wire::Envelope::parse(
        &bytes,
        bytes.len(),
        (wire::Limits::default()).max_frame_bytes
    )
    .and_then(|envelope| envelope.decode(wire::Limits::default(), &mut budget))
    .is_err());
    Ok(())
}

#[test]
fn capture_truncation_and_frame_budget_fail_before_schema_allocation() -> TestResult {
    let bytes = ethernet(&payload(2, true, true)?, Some(0))?;
    for cut in 0..bytes.len() {
        let mut budget = DecodeBudget::new(asn1::Limits::default())?;
        assert!(wire::Envelope::parse(
            &bytes[..cut],
            bytes.len(),
            (wire::Limits::default()).max_frame_bytes
        )
        .and_then(|envelope| envelope.decode(wire::Limits::default(), &mut budget))
        .is_err());
        assert_eq!(budget.usage().allocation_bytes, 0);
    }
    let mut budget = DecodeBudget::new(asn1::Limits::default())?;
    let limits = wire::Limits {
        max_frame_bytes: bytes.len() - 1,
        ..wire::Limits::default()
    };
    assert!(matches!(
        wire::Envelope::parse(&bytes, bytes.len(), (limits).max_frame_bytes)
            .and_then(|envelope| envelope.decode(limits, &mut budget)),
        Err(ProtocolError::LimitExceeded {
            resource: "GOOSE captured frame bytes",
            ..
        })
    ));
    assert_eq!(budget.usage().allocation_bytes, 0);
    Ok(())
}

#[test]
fn complete_member_count_and_shared_budget_are_never_silently_truncated() -> TestResult {
    let mut pdu = payload(2, true, true)?;
    let count = pdu
        .windows(3)
        .position(|bytes| bytes == [0x8a, 1, 2])
        .ok_or("member-count field absent")?;
    pdu[count + 2] = 1;
    let mut budget = DecodeBudget::new(asn1::Limits::default())?;
    assert!(wire::decode_pdu(&pdu, wire::Limits::default(), &mut budget).is_err());
    let pdu = payload(2, true, true)?;
    let mut budget = DecodeBudget::new(asn1::Limits::default())?;
    let limits = wire::Limits {
        max_members: 1,
        ..wire::Limits::default()
    };
    assert!(matches!(
        wire::decode_pdu(&pdu, limits, &mut budget),
        Err(ProtocolError::LimitExceeded {
            resource: "GOOSE data-set members",
            limit: 1
        })
    ));
    let mut budget = DecodeBudget::new(asn1::Limits {
        max_allocation_bytes: 1,
        ..asn1::Limits::default()
    })?;
    assert!(matches!(
        wire::decode_pdu(&pdu, wire::Limits::default(), &mut budget),
        Err(ProtocolError::LimitExceeded {
            resource: "ASN.1 schema allocation",
            ..
        })
    ));
    Ok(())
}

#[test]
fn reordered_flags_and_unknown_extensions_are_rejected() -> TestResult {
    let mut pdu = payload(1, true, true)?;
    let flags = pdu
        .windows(3)
        .position(|bytes| bytes == [0x87, 1, 0])
        .ok_or("flag field absent")?;
    pdu[flags] = 0x86;
    let mut budget = DecodeBudget::new(asn1::Limits::default())?;
    assert!(wire::decode_pdu(&pdu, wire::Limits::default(), &mut budget).is_err());
    let mut writer = Writer::new(EncodeLimits::default())?;
    writer.constructed(
        Tag::new(Class::Application, true, 1),
        LengthForm::Definite,
        |writer| writer.primitive(tag(12, false), &[0]),
    )?;
    let bytes = writer.finish()?;
    let mut budget = DecodeBudget::new(asn1::Limits::default())?;
    assert!(matches!(
        wire::decode_pdu(&bytes, wire::Limits::default(), &mut budget),
        Err(ProtocolError::UnsupportedAssociation { layer: "GOOSE", .. })
    ));
    Ok(())
}

#[test]
fn constructed_references_use_octet_segments_under_the_same_owner_budget() -> TestResult {
    // X.690 (12/1997) 8.20.3/8.20.5.4 explicitly encode constructed
    // VisibleString segments as universal OCTET STRING, not VisibleString tags.
    let original = payload(1, true, true)?;
    let mut rewritten = Vec::new();
    rewritten.extend_from_slice(&[original[0], original[1] + 4, 0xa0, 5, 4, 1, b'g', 4, 0]);
    rewritten.extend_from_slice(&original[5..]);
    let mut budget = DecodeBudget::new(asn1::Limits::default())?;
    let observed = wire::decode_pdu(&rewritten, wire::Limits::default(), &mut budget)?;
    assert_eq!(observed.control_block_reference.as_ref(), "g");
    assert!(matches!(observed.control_block_reference, Cow::Owned(_)));
    assert!(budget.usage().allocation_bytes > 0);
    rewritten[4] = 0x1a;
    let mut budget = DecodeBudget::new(asn1::Limits::default())?;
    assert!(wire::decode_pdu(&rewritten, wire::Limits::default(), &mut budget).is_err());
    Ok(())
}

#[test]
fn independent_publisher_frames_preserve_quality_time_and_nonzero_rollovers() -> TestResult {
    let capture = include_str!("fixtures/goose_peer_vectors.txt");
    let mut count = 0;
    for line in capture.lines() {
        let (label, hex) = line.split_once('=').ok_or("invalid captured vector")?;
        if hex.len() % 2 != 0 || !hex.is_ascii() {
            return Err("invalid captured frame hex".into());
        }
        let bytes = (0..hex.len())
            .step_by(2)
            .map(|index| u8::from_str_radix(&hex[index..index + 2], 16))
            .collect::<Result<Vec<_>, _>>()?;
        let mut budget = DecodeBudget::new(asn1::Limits::default())?;
        let frame = wire::Envelope::parse(
            &bytes,
            bytes.len(),
            (wire::Limits::default()).max_frame_bytes,
        )
        .and_then(|envelope| envelope.decode(wire::Limits::default(), &mut budget))?;
        assert_eq!(frame.ethernet.source, [2, 17, 34, 51, 68, 85]);
        assert_eq!(frame.header.app_id, 0x1000);
        assert_eq!(
            frame.pdu.control_block_reference,
            "FixtureLD/LLN0$GO$events"
        );
        assert_eq!(frame.pdu.data_set_reference, "FixtureLD/LLN0$values");
        assert_eq!(frame.pdu.goose_id.as_deref(), Some("fixture-events"));
        assert_eq!(frame.pdu.configuration_revision, 42);
        assert_eq!(frame.pdu.time_allowed_to_live, 1000);
        let [Data::Boolean(true), Data::BitString(quality), Data::UtcTime(source_time), Data::Boolean(true)] =
            frame.pdu.members.as_slice()
        else {
            return Err("publisher member order or type changed".into());
        };
        let quality = quality.as_bits()?;
        assert_eq!(
            quality.bytes().len() * 8 - usize::from(quality.unused_bits()),
            13
        );
        assert_eq!(*source_time, [0, 0, 0, 2, 0x12, 0x34, 0x56, 0x9f]);
        assert_ne!(frame.pdu.timestamp, *source_time);
        assert_eq!(frame.pdu.flag, Some(label == "simulation"));
        assert_eq!(
            frame.pdu.needs_commissioning,
            Some(label == "commissioning")
        );
        match label {
            "untagged" => assert_eq!(frame.ethernet.vlan, Vlan::Untagged),
            "vlan_zero" => assert_eq!(
                frame.ethernet.vlan,
                Vlan::Tagged {
                    identifier: 0,
                    priority: 5,
                    drop_eligible: false
                }
            ),
            "vlan_high" => assert_eq!(
                frame.ethernet.vlan,
                Vlan::Tagged {
                    identifier: 4094,
                    priority: 5,
                    drop_eligible: false
                }
            ),
            "max_counters" => assert_eq!(
                (frame.pdu.state_number, frame.pdu.sequence_number),
                (u32::MAX, u32::MAX)
            ),
            "sq_rollover" => assert_eq!(
                (frame.pdu.state_number, frame.pdu.sequence_number),
                (u32::MAX, 1)
            ),
            "st_rollover" => {
                assert_eq!((frame.pdu.state_number, frame.pdu.sequence_number), (1, 0))
            }
            "simulation" => {
                // The fixed reference publisher sets its PDU flag but leaves
                // Reserved1 zero. Decoding must retain that discrepancy for admission.
                assert_eq!(frame.header.reserved_one, 0);
                assert_eq!(frame.pdu.flag, Some(true));
            }
            "commissioning" => {}
            _ => return Err("unexpected publisher capture label".into()),
        }
        count += 1;
    }
    assert_eq!(count, 8);
    Ok(())
}
