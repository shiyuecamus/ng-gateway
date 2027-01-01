//! BER-valid fault schedules built from an independently captured GI report.
//! The peer did not transmit these segmented variants; wire interoperability
//! for segmentation remains an external R2 gate.

use ber::{DecodeBudget as BerDecodeBudget, Limits as BerLimits};
use bytes::Bytes;
use codec::Limits as CodecLimits;
use ng_proto_iec61850::{
    asn1::{DecodeBudget, Limits as BudgetLimits},
    ber::{self, BitString, Class, EncodeLimits, LengthForm, Reader, Tag, Value, Writer},
    error::ProtocolError,
    mms::{
        codec,
        owner::UnconfirmedFrame,
        report::{
            self,
            binding::{Binding, Issue},
            order::{self, Disposition, Outcome as OrderOutcome},
            segments::{Assembler, Invalidation, Limits, Outcome},
            Report,
        },
    },
};
use order::{Guard, Limits as OrderLimits};
use report::Limits as ReportLimits;
use std::{str as std_str, sync::Arc};

const CAPTURE: &str = include_str!("fixtures/mms_peer_r1_vectors.txt");

fn vector(name: &str) -> Bytes {
    let encoded = CAPTURE
        .lines()
        .find_map(|line| line.strip_prefix(&format!("{name}=")))
        .expect("independent report fixture exists");
    Bytes::from(
        encoded
            .as_bytes()
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| {
                u8::from_str_radix(std_str::from_utf8(pair).expect("fixture ASCII"), 16)
                    .expect("fixture hex")
            })
            .collect::<Vec<_>>(),
    )
}

fn context(number: u32, constructed: bool) -> Tag {
    Tag::new(Class::Context, constructed, number)
}

fn encoded_fragment(
    source: &Bytes,
    sequence: u64,
    sub_sequence: Option<u16>,
    more: Option<bool>,
    members: &[usize],
    reason_override: Option<u8>,
) -> Result<Bytes, ProtocolError> {
    if sub_sequence.is_some() != more.is_some() {
        return Err(ProtocolError::InvalidMms("test segment fields disagree"));
    }
    let mut decode = BerDecodeBudget::new(BerLimits::default())?;
    let mut reader = Reader::new(source, &mut decode)?;
    let root = reader
        .read()?
        .ok_or(ProtocolError::InvalidMms("empty report fixture"))?;
    reader.finish()?;
    let Value::Constructed(outer) = &root.value else {
        return Err(ProtocolError::InvalidMms("report PDU must be constructed"));
    };
    let Some(service) = outer.first() else {
        return Err(ProtocolError::InvalidMms("missing report service"));
    };
    let Value::Constructed(service_fields) = &service.value else {
        return Err(ProtocolError::InvalidMms(
            "report service must be constructed",
        ));
    };
    let Some(results) = service_fields.get(1) else {
        return Err(ProtocolError::InvalidMms("missing captured report results"));
    };
    let Value::Constructed(elements) = &results.value else {
        return Err(ProtocolError::InvalidMms(
            "report results must be constructed",
        ));
    };
    if root.tag != context(3, true)
        || service.tag != context(0, true)
        || results.tag != context(0, true)
        || elements.len() != 15
    {
        return Err(ProtocolError::InvalidMms(
            "unexpected captured report layout",
        ));
    }
    let Some(access) = service_fields.first() else {
        return Err(ProtocolError::InvalidMms("missing captured RPT name"));
    };
    let mut mask = 0u8;
    for index in members {
        if *index >= 3 {
            return Err(ProtocolError::InvalidMms("test member index"));
        }
        let bit = 0x80u8 >> index;
        if mask & bit != 0 {
            return Err(ProtocolError::InvalidMms("duplicate test member"));
        }
        mask |= bit;
    }
    let options = [0x7b, if sub_sequence.is_some() { 0xc0 } else { 0x80 }];
    let mut writer = Writer::new(EncodeLimits::default())?;
    writer.constructed(context(3, true), LengthForm::Definite, |writer| {
        writer.constructed(context(0, true), LengthForm::Definite, |writer| {
            writer.element(access)?;
            writer.constructed(context(0, true), LengthForm::Definite, |writer| {
                writer.element(&elements[0])?;
                writer.bit_string(context(4, false), BitString::new(6, &options)?)?;
                writer.unsigned_u64(context(6, false), sequence)?;
                for field in elements.iter().take(8).skip(3) {
                    writer.element(field)?;
                }
                if let (Some(sub_sequence), Some(more)) = (sub_sequence, more) {
                    writer.unsigned_u64(context(6, false), u64::from(sub_sequence))?;
                    writer.boolean(context(3, false), more)?;
                }
                writer.bit_string(context(4, false), BitString::new(5, &[mask])?)?;
                for index in members {
                    writer.element(&elements[9 + index])?;
                }
                for index in members {
                    if let Some(reason) = reason_override {
                        writer.bit_string(context(4, false), BitString::new(2, &[reason])?)?;
                    } else {
                        writer.element(&elements[12 + index])?;
                    }
                }
                Ok(())
            })
        })
    })?;
    writer.finish()
}

fn binding() -> Result<Binding, ProtocolError> {
    Binding::new(
        "LLN0$RP$brcbEV1".into(),
        "SampleIEDDevice1/LLN0$dataset1".into(),
        1,
        vec!["a".into(), "b".into(), "c".into()],
        true,
        ReportLimits::default(),
    )
}

fn assembler(limits: Limits) -> Result<Assembler, ProtocolError> {
    Assembler::new(17, Arc::new(binding()?), ReportLimits::default(), limits, 0)
}

fn ingest<'owner, 'wire>(
    owner: &'owner mut Assembler,
    association: u64,
    frame: &'wire Bytes,
    now_ms: u64,
) -> Result<Outcome<'owner, 'wire>, ProtocolError> {
    let mut budget = DecodeBudget::new(BudgetLimits::default())?;
    let decoded = UnconfirmedFrame::decode(frame, CodecLimits::default(), &mut budget)?;
    owner.ingest(association, decoded, now_ms)
}

fn parsed_report(raw: &[u8]) -> Result<Report<'_>, ProtocolError> {
    let mut budget = DecodeBudget::new(BudgetLimits::default())?;
    let frame = UnconfirmedFrame::decode(raw, CodecLimits::default(), &mut budget)?;
    report::decode(frame.into_report(), 3, ReportLimits::default())
}

#[test]
fn interleaved_segments_complete_without_releasing_another_report_or_its_byte_quota(
) -> Result<(), ProtocolError> {
    let source = vector("information_report_gi_ed2");
    let first = encoded_fragment(&source, 10, Some(0), Some(true), &[0], None)?;
    let newer_change = encoded_fragment(&source, 11, None, None, &[2], Some(0x40))?;
    let other_first = encoded_fragment(&source, 12, Some(0), Some(true), &[1], None)?;
    let last = encoded_fragment(&source, 10, Some(1), Some(false), &[1, 2], None)?;
    let other_last = encoded_fragment(&source, 12, Some(1), Some(false), &[0, 2], None)?;
    let mut owner = assembler(Limits::default())?;
    owner.begin_continuity()?;
    let base = owner.retained_bytes();
    assert!(matches!(
        ingest(&mut owner, 17, &first, 1)?,
        Outcome::Pending
    ));
    assert!(owner.retained_bytes() > base);
    assert!(matches!(
        ingest(&mut owner, 17, &newer_change, 2)?,
        Outcome::Single(report) if report.sequence_number == Some(11)
            && report.members[0].reason.as_ref().is_some_and(|reason| reason.data_change)
    ));
    assert!(matches!(
        ingest(&mut owner, 17, &other_first, 3)?,
        Outcome::Pending
    ));
    assert_eq!(owner.pending_count(), 2);
    assert_eq!(owner.baseline_entry(), None);
    match ingest(&mut owner, 17, &last, 4)? {
        Outcome::Segments(completed) => {
            assert_eq!(completed.len(), 2);
            assert_eq!(completed.frame(0), Some(first.as_ref()));
            assert_eq!(completed.frame(1), Some(last.as_ref()));
            assert!(completed.retained_bytes() > base);
        }
        _ => {
            return Err(ProtocolError::InvalidMms(
                "first segmented report incomplete",
            ))
        }
    }
    assert_eq!(owner.pending_count(), 1);
    assert_eq!(owner.baseline_entry(), None);
    assert!(owner.retained_bytes() > base);
    match ingest(&mut owner, 17, &other_last, 5)? {
        Outcome::Segments(completed) => assert_eq!(completed.len(), 2),
        _ => {
            return Err(ProtocolError::InvalidMms(
                "second segmented report incomplete",
            ))
        }
    }
    assert_eq!(owner.pending_count(), 0);
    assert_eq!(
        owner.baseline_entry().as_ref().map(<[u8; 8]>::as_slice),
        parsed_report(&other_last)?.entry_id.as_deref()
    );
    assert_eq!(owner.retained_bytes(), base);
    Ok(())
}

#[test]
fn interleaved_receipts_advance_only_to_an_admitted_position() -> Result<(), ProtocolError> {
    let original = vector("information_report_gi_ed2");
    let report = parsed_report(&original)?;
    let entry = report
        .entry_id
        .as_deref()
        .ok_or(ProtocolError::InvalidMms("missing test EntryID"))?;
    let positions: Vec<_> = original
        .windows(8)
        .enumerate()
        .filter(|(_, raw)| *raw == entry)
        .map(|(i, _)| i)
        .collect();
    let [offset] = positions.as_slice() else {
        return Err(ProtocolError::InvalidMms("ambiguous test EntryID"));
    };
    let source = |id: [u8; 8]| {
        let mut raw = original.to_vec();
        raw[*offset..*offset + 8].copy_from_slice(&id);
        Bytes::from(raw)
    };
    // The newer report has a numerically smaller opaque identifier, and SqNum wraps.
    let a = [0xf1; 8];
    let b = [0x23; 8];
    let first = encoded_fragment(&source(a), 65535, Some(0), Some(true), &[0], None)?;
    let second = encoded_fragment(&source(b), 0, None, None, &[1], Some(0x40))?;
    let last = encoded_fragment(&source(a), 65535, Some(1), Some(false), &[1, 2], None)?;
    for (accept_b, accept_a, expected) in [
        (true, false, Some(b)),
        (false, true, Some(a)),
        (true, true, Some(b)),
        (false, false, None),
    ] {
        let mut owner = assembler(Limits::default())?;
        owner.begin_continuity()?;
        assert!(matches!(
            ingest(&mut owner, 17, &first, 1)?,
            Outcome::Pending
        ));
        assert!(matches!(
            ingest(&mut owner, 17, &second, 2)?,
            Outcome::Single(_)
        ));
        assert_eq!(owner.admitted_prefix(accept_b), None);
        assert!(matches!(
            ingest(&mut owner, 17, &last, 3)?,
            Outcome::Segments(_)
        ));
        assert_eq!(owner.admitted_prefix(accept_a), expected);
        assert_eq!(owner.admitted_prefix(true), None);
    }
    Ok(())
}

#[test]
fn gi_wire_continuity_anchors_after_history_and_rejects_a_missing_report(
) -> Result<(), ProtocolError> {
    let source = vector("information_report_gi_ed2");
    let history = encoded_fragment(&source, 1, None, None, &[0], None)?;
    let historical_gap = encoded_fragment(&source, 5, None, None, &[1], None)?;
    let last_before_wrap = encoded_fragment(&source, u64::from(u16::MAX), None, None, &[0], None)?;
    let wrapped = encoded_fragment(&source, 0, None, None, &[1], None)?;
    let missing_one = encoded_fragment(&source, 2, None, None, &[2], None)?;
    let mut owner = assembler(Limits::default())?;
    assert!(matches!(
        ingest(&mut owner, 17, &history, 1)?,
        Outcome::Single(_)
    ));
    assert!(matches!(
        ingest(&mut owner, 17, &historical_gap, 2)?,
        Outcome::Single(_)
    ));
    owner.begin_continuity()?;
    assert!(owner.begin_continuity().is_err());
    assert!(matches!(
        ingest(&mut owner, 17, &last_before_wrap, 3)?,
        Outcome::Single(_)
    ));
    assert!(matches!(
        ingest(&mut owner, 17, &wrapped, 4)?,
        Outcome::Single(_)
    ));
    assert!(matches!(
        ingest(&mut owner, 17, &missing_one, 5)?,
        Outcome::ResyncRequired(Invalidation::SequenceGap)
    ));
    assert_eq!(owner.expire(6)?, Some(Invalidation::SequenceGap));
    assert_eq!(owner.baseline_entry(), None);
    Ok(())
}

#[test]
fn a_historical_gi_cannot_straddle_the_new_request_boundary() -> Result<(), ProtocolError> {
    let source = vector("information_report_gi_ed2");
    let first = encoded_fragment(&source, 10, Some(0), Some(true), &[0], None)?;
    let last = encoded_fragment(&source, 10, Some(1), Some(false), &[1, 2], None)?;
    let mut owner = assembler(Limits::default())?;
    let original = owner.retained_bytes();
    assert!(matches!(
        ingest(&mut owner, 17, &first, 1)?,
        Outcome::Pending
    ));
    assert!(matches!(
        owner.begin_continuity(),
        Err(ProtocolError::InvalidConfiguration(_))
    ));
    assert_eq!(owner.pending_count(), 1);
    assert!(matches!(
        ingest(&mut owner, 17, &last, 2)?,
        Outcome::Segments(_)
    ));
    assert_eq!(owner.retained_bytes(), original);
    owner.begin_continuity()?;
    let next = encoded_fragment(&source, 11, Some(0), Some(true), &[0], None)?;
    let end = encoded_fragment(&source, 11, Some(1), Some(false), &[1, 2], None)?;
    assert!(matches!(
        ingest(&mut owner, 17, &next, 3)?,
        Outcome::Pending
    ));
    assert!(matches!(
        ingest(&mut owner, 17, &end, 4)?,
        Outcome::Segments(_)
    ));
    assert_eq!(owner.retained_bytes(), original);
    Ok(())
}

#[test]
fn newer_change_wins_when_an_older_segmented_gi_finishes_later() -> Result<(), ProtocolError> {
    let source = vector("information_report_gi_ed2");
    let gi_first = encoded_fragment(&source, 22, Some(0), Some(true), &[0, 1], None)?;
    let change = encoded_fragment(&source, 23, None, None, &[2], Some(0x40))?;
    let gi_last = encoded_fragment(&source, 22, Some(1), Some(false), &[2], None)?;
    let binding = Arc::new(binding()?);
    let mut segments = Assembler::new(
        17,
        Arc::clone(&binding),
        ReportLimits::default(),
        Limits::default(),
        0,
    )?;
    let mut order = Guard::new(binding, OrderLimits::default())?;
    assert!(matches!(
        ingest(&mut segments, 17, &gi_first, 1)?,
        Outcome::Pending
    ));
    match ingest(&mut segments, 17, &change, 2)? {
        Outcome::Single(report) => match order.plan(&[report]) {
            OrderOutcome::Plan(plan) => {
                assert_eq!(plan.decisions()[0].disposition, Disposition::Use);
                assert!(!plan.gi_coverage_candidate());
                plan.commit();
            }
            OrderOutcome::ResyncRequired(_) => {
                return Err(ProtocolError::InvalidMms("newer change was rejected"));
            }
        },
        _ => return Err(ProtocolError::InvalidMms("change report was not complete")),
    }
    match ingest(&mut segments, 17, &gi_last, 3)? {
        Outcome::Segments(completed) => {
            let mut reports = Vec::new();
            for index in 0..completed.len() {
                let bytes = completed
                    .frame(index)
                    .ok_or(ProtocolError::InvalidMms("missing complete segment"))?;
                reports.push(parsed_report(bytes)?);
            }
            match order.plan(&reports) {
                OrderOutcome::Plan(plan) => {
                    assert_eq!(
                        plan.decisions()
                            .iter()
                            .map(|decision| decision.disposition)
                            .collect::<Vec<_>>(),
                        [Disposition::Use, Disposition::Use, Disposition::Older]
                    );
                    assert!(plan.gi_coverage_candidate());
                    plan.commit();
                }
                OrderOutcome::ResyncRequired(_) => {
                    return Err(ProtocolError::InvalidMms("GI sequence was rejected"));
                }
            }
        }
        _ => return Err(ProtocolError::InvalidMms("GI segments did not complete")),
    }
    assert_eq!(order.last_sequence(0), Some(22));
    assert_eq!(order.last_sequence(1), Some(22));
    assert_eq!(order.last_sequence(2), Some(23));
    Ok(())
}

#[test]
fn missing_first_gap_repeated_member_and_changed_segment_identity_are_sticky(
) -> Result<(), ProtocolError> {
    let source = vector("information_report_gi_ed2");
    let first = encoded_fragment(&source, 10, Some(0), Some(true), &[0], None)?;
    let missing_first = encoded_fragment(&source, 10, Some(1), Some(false), &[1], None)?;
    let gap = encoded_fragment(&source, 10, Some(2), Some(false), &[1], None)?;
    let duplicate = encoded_fragment(&source, 10, Some(1), Some(false), &[0], None)?;
    let collision = encoded_fragment(&source, 10, None, None, &[1], None)?;
    let mut owner = assembler(Limits::default())?;
    assert!(matches!(
        ingest(&mut owner, 17, &missing_first, 1)?,
        Outcome::ResyncRequired(Invalidation::MissingFirstSegment)
    ));
    assert!(matches!(
        ingest(&mut owner, 17, &first, 2)?,
        Outcome::ResyncRequired(Invalidation::MissingFirstSegment)
    ));

    let mut owner = assembler(Limits::default())?;
    ingest(&mut owner, 17, &first, 1)?;
    assert!(matches!(
        ingest(&mut owner, 17, &gap, 2)?,
        Outcome::ResyncRequired(Invalidation::SegmentGap)
    ));

    let mut owner = assembler(Limits::default())?;
    ingest(&mut owner, 17, &first, 1)?;
    assert!(matches!(
        ingest(&mut owner, 17, &duplicate, 2)?,
        Outcome::ResyncRequired(Invalidation::RepeatedMember)
    ));

    let mut owner = assembler(Limits::default())?;
    ingest(&mut owner, 17, &first, 1)?;
    assert!(matches!(
        ingest(&mut owner, 17, &collision, 2)?,
        Outcome::ResyncRequired(Invalidation::SequenceCollision)
    ));
    Ok(())
}

#[test]
fn overflow_wrong_association_expiry_and_capacity_require_a_new_verified_owner(
) -> Result<(), ProtocolError> {
    let source = vector("information_report_gi_ed2");
    let first = encoded_fragment(&source, 10, Some(0), Some(true), &[0], None)?;
    let second_partial = encoded_fragment(&source, 11, Some(0), Some(true), &[1], None)?;
    let one_segment = encoded_fragment(&source, 11, Some(0), Some(false), &[1], None)?;
    let last = encoded_fragment(&source, 10, Some(1), Some(false), &[1], None)?;
    let mut owner = assembler(Limits::default())?;
    assert!(matches!(
        ingest(&mut owner, 18, &one_segment, 1)?,
        Outcome::ResyncRequired(Invalidation::WrongAssociation)
    ));
    let mut owner = assembler(Limits::default())?;
    let overflow = vector("information_report");
    assert!(matches!(
        ingest(&mut owner, 17, &overflow, 1)?,
        Outcome::ResyncRequired(Invalidation::Binding(Issue::BufferOverflow))
    ));

    let limits = Limits {
        segment_timeout_ms: 10,
        ..Limits::default()
    };
    let mut owner = assembler(limits)?;
    let base = owner.retained_bytes();
    ingest(&mut owner, 17, &first, 1)?;
    assert_eq!(owner.next_deadline_ms(), Some(11));
    assert_eq!(owner.expire(11)?, Some(Invalidation::Expired));
    assert_eq!(owner.pending_count(), 0);
    assert_eq!(owner.retained_bytes(), base);
    assert!(matches!(
        ingest(&mut owner, 17, &one_segment, 12)?,
        Outcome::ResyncRequired(Invalidation::Expired)
    ));

    let limits = Limits {
        max_pending_reports: 1,
        ..Limits::default()
    };
    let mut owner = assembler(limits)?;
    ingest(&mut owner, 17, &first, 1)?;
    match ingest(&mut owner, 17, &one_segment, 2)? {
        Outcome::Segments(completed) => assert_eq!(completed.len(), 1),
        _ => {
            return Err(ProtocolError::InvalidMms(
                "one-segment report not completed",
            ))
        }
    }
    assert_eq!(owner.pending_count(), 1);
    assert!(matches!(
        ingest(&mut owner, 17, &second_partial, 3)?,
        Outcome::ResyncRequired(Invalidation::Capacity)
    ));

    let limits = Limits {
        max_segments_per_report: 1,
        ..Limits::default()
    };
    let mut owner = assembler(limits)?;
    ingest(&mut owner, 17, &first, 1)?;
    assert!(matches!(
        ingest(&mut owner, 17, &last, 2)?,
        Outcome::ResyncRequired(Invalidation::Capacity)
    ));

    let owner = assembler(Limits::default())?;
    let base = owner.retained_bytes();
    let limits = Limits {
        max_pending_bytes: base + 16,
        ..Limits::default()
    };
    let mut owner = assembler(limits)?;
    assert!(matches!(
        ingest(&mut owner, 17, &first, 1)?,
        Outcome::ResyncRequired(Invalidation::Capacity)
    ));

    let mut malformed = one_segment.to_vec();
    let offset = malformed
        .windows(5)
        .position(|field| field == [0x84, 0x03, 0x06, 0x7b, 0xc0])
        .ok_or(ProtocolError::InvalidMms(
            "missing reported OptFlds in test frame",
        ))?;
    malformed[offset + 3] = 0xfb;
    let malformed = Bytes::from(malformed);
    let mut owner = assembler(Limits::default())?;
    assert!(matches!(
        ingest(&mut owner, 17, &malformed, 1),
        Err(ProtocolError::InvalidMms(
            "reported OptFlds must have ten bits and a clear reserved bit"
        ))
    ));
    assert_eq!(owner.expire(2)?, Some(Invalidation::MalformedReport));
    Ok(())
}
