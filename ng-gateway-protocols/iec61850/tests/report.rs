use codec::Limits;
use ng_proto_iec61850::{
    asn1::{BitStringValue, DecodeBudget, Limits as BudgetLimits},
    ber::BitString,
    error::ProtocolError,
    mms::{
        codec::{self, InformationReport, ObjectName, Pdu, VariableAccess},
        data::{AccessError, AccessResult, Data},
        owner::Ticket,
        report::{
            self,
            baseline::{Gate, Issue as BaselineIssue, Observation, State as BaselineState},
            binding::{Binding, Issue},
            order::{
                self, Disposition, Invalidation as OrderInvalidation, Outcome as OrderOutcome,
            },
            Report,
        },
    },
};
use order::{Guard, Limits as OrderLimits};
use report::{Limits as ReportLimits, Reason};
use std::{borrow::Cow, error::Error as StdError, str as std_str, sync::Arc};

const CAPTURE: &str = include_str!("fixtures/mms_peer_r1_vectors.txt");

fn vector(name: &str) -> Vec<u8> {
    let encoded = CAPTURE
        .lines()
        .find_map(|line| line.strip_prefix(&format!("{name}=")))
        .expect("independent report fixture exists");
    encoded
        .as_bytes()
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| {
            u8::from_str_radix(std_str::from_utf8(pair).expect("fixture ASCII"), 16)
                .expect("fixture hex")
        })
        .collect()
}

fn decode_information(bytes: &[u8]) -> Result<InformationReport<'_>, ProtocolError> {
    let mut budget = DecodeBudget::new(BudgetLimits::default())?;
    match codec::decode(bytes, Limits::default(), &mut budget)? {
        Pdu::Unconfirmed(report) => Ok(report),
        _ => Err(ProtocolError::InvalidMms(
            "fixture is not InformationReport",
        )),
    }
}

fn active_binding(buffered: bool) -> Result<Binding, ProtocolError> {
    Binding::new(
        "LLN0$RP$brcbEV1".into(),
        "SampleIEDDevice1/LLN0$dataset1".into(),
        1,
        vec!["a".into(), "b".into(), "c".into()],
        buffered,
        ReportLimits::default(),
    )
}

fn commit_report(owner: &mut Guard, report: Report<'_>) -> Result<Vec<Disposition>, ProtocolError> {
    match owner.plan(&[report]) {
        OrderOutcome::Plan(plan) => {
            let dispositions = plan
                .decisions()
                .iter()
                .map(|decision| decision.disposition)
                .collect();
            plan.commit();
            Ok(dispositions)
        }
        OrderOutcome::ResyncRequired(_) => Err(ProtocolError::InvalidMms(
            "test report required an unexpected resync",
        )),
    }
}

#[test]
fn independent_editions_preserve_brcb_report_fields_and_member_order() -> Result<(), ProtocolError>
{
    for name in [
        "information_report_ed1",
        "information_report",
        "information_report_ed21",
    ] {
        let bytes = vector(name);
        let report = report::decode(decode_information(&bytes)?, 3, ReportLimits::default())?;
        assert_eq!(report.id, "LLN0$RP$brcbEV1");
        assert!(report.options.sequence_number);
        assert!(report.options.report_time_stamp);
        assert!(report.options.reason_for_inclusion);
        assert!(report.options.data_set_name);
        assert!(!report.options.data_reference);
        assert!(report.options.buffer_overflow);
        assert!(report.options.entry_id);
        assert!(report.options.conf_rev);
        assert!(!report.options.segmentation);
        assert_eq!(report.sequence_number, Some(0));
        assert!(report.time_of_entry.is_some());
        assert_eq!(
            report.data_set.as_deref(),
            Some("SampleIEDDevice1/LLN0$dataset1")
        );
        assert_eq!(report.buffer_overflow, Some(true));
        assert_eq!(report.entry_id.as_deref().map(<[u8]>::len), Some(8));
        assert_eq!(report.conf_rev, Some(1));
        assert_eq!(report.sub_sequence_number, None);
        assert_eq!(report.more_segments_follow, None);
        assert_eq!(report.member_count, 3);
        assert_eq!(report.inclusion.as_bits()?.len(), 3);
        assert_eq!(report.members.len(), 3);
        for (index, member) in report.members.iter().enumerate() {
            assert_eq!(member.index, index);
            assert!(member.reference.is_none());
            assert!(matches!(member.value, AccessResult::Success(_)));
            assert!(matches!(
                &member.reason,
                Some(reason) if reason.integrity && !reason.general_interrogation
            ));
        }
        assert!(matches!(
            report.members[2].value,
            AccessResult::Success(Data::Integer(0))
        ));
    }
    Ok(())
}

#[test]
fn independent_editions_preserve_urcb_report_fields_and_binding() -> Result<(), ProtocolError> {
    let binding = Binding::new(
        "LLN0$RP$urcbEV1".into(),
        "SampleIEDDevice1/LLN0$dataset1".into(),
        1,
        vec![
            "SampleIEDDevice1/LLN0$ST$Mod$q".into(),
            "SampleIEDDevice1/MMXU1$ST$Mod$q".into(),
            "SampleIEDDevice1/MMXU1$CF$Mod$ctlModel".into(),
        ],
        false,
        ReportLimits::default(),
    )?;
    for edition in ["ed1", "ed2", "ed21"] {
        let bytes = vector(&format!("information_report_urcb_{edition}"));
        let report = report::decode(decode_information(&bytes)?, 3, ReportLimits::default())?;
        assert_eq!(report.id, "LLN0$RP$urcbEV1");
        assert_eq!(report.sequence_number, Some(0));
        assert_eq!(report.conf_rev, Some(1));
        assert_eq!(report.member_count, 3);
        assert!(!report.options.buffer_overflow);
        assert!(!report.options.entry_id);
        assert_eq!(report.buffer_overflow, None);
        assert_eq!(report.entry_id, None);
        assert!(report.members.iter().all(|member| matches!(
            &member.reason,
            Some(reason)
                if reason.general_interrogation && !reason.integrity && !reason.unknown_set
        )));
        assert_eq!(binding.validate(&report), Ok(()));
    }
    Ok(())
}

#[test]
fn independent_gi_reports_are_distinct_from_earlier_integrity_reports() -> Result<(), ProtocolError>
{
    for name in [
        "information_report_gi_ed1",
        "information_report_gi_ed2",
        "information_report_gi_ed21",
    ] {
        let bytes = vector(name);
        let report = report::decode(decode_information(&bytes)?, 3, ReportLimits::default())?;
        assert_eq!(report.buffer_overflow, Some(false));
        assert_eq!(report.members.len(), 3);
        for member in &report.members {
            assert!(matches!(
                &member.reason,
                Some(reason)
                    if reason.general_interrogation && !reason.integrity && !reason.unknown_set
            ));
        }
    }
    Ok(())
}

#[test]
fn gi_report_before_write_ack_needs_host_receipt_before_current() -> Result<(), ProtocolError> {
    let binding = Arc::new(active_binding(true)?);
    let mut order = Guard::new(binding, OrderLimits::default())?;
    let bytes = vector("information_report_gi_ed2");
    let report = report::decode(decode_information(&bytes)?, 3, ReportLimits::default())?;
    let OrderOutcome::Plan(plan) = order.plan(&[report]) else {
        return Err(ProtocolError::InvalidMms(
            "independent GI report required resync",
        ));
    };
    assert!(plan.gi_coverage_candidate());
    let ticket = Ticket {
        association: 9,
        invoke_id: 17,
    };
    let mut gate = Gate::new(ticket, 3, 100, 0)
        .map_err(|_| ProtocolError::InvalidMms("GI gate construction failed"))?;
    gate.send_started(ticket, 1)
        .map_err(|_| ProtocolError::InvalidMms("GI send start failed"))?;
    assert_eq!(gate.observe(9, 3, &plan, 2), Ok(Observation::GiCandidate));
    assert_eq!(gate.state(), BaselineState::AwaitEvidence);
    plan.commit();
    assert_eq!(
        gate.host_accepted(true, 3),
        Err(BaselineIssue::UnexpectedTransition)
    );
    assert_eq!(gate.state(), BaselineState::Invalid);
    let mut gate = Gate::new(ticket, 3, 100, 0)
        .map_err(|_| ProtocolError::InvalidMms("GI gate reconstruction failed"))?;
    gate.send_started(ticket, 1)
        .map_err(|_| ProtocolError::InvalidMms("GI send start failed"))?;
    let report = report::decode(decode_information(&bytes)?, 3, ReportLimits::default())?;
    let mut order = Guard::new(Arc::new(active_binding(true)?), OrderLimits::default())?;
    let OrderOutcome::Plan(plan) = order.plan(&[report]) else {
        return Err(ProtocolError::InvalidMms(
            "independent GI report required resync",
        ));
    };
    assert_eq!(gate.observe(9, 3, &plan, 2), Ok(Observation::GiCandidate));
    plan.commit();
    assert_eq!(gate.write_result(ticket, true, 3), Ok(()));
    assert_eq!(gate.state(), BaselineState::ReadyForHost);
    assert_eq!(gate.host_accepted(true, 4), Ok(()));
    assert_eq!(gate.state(), BaselineState::Current);
    Ok(())
}

#[test]
fn gi_gate_rejects_other_epochs_rejection_and_deadline() -> Result<(), ProtocolError> {
    let ticket = Ticket {
        association: 19,
        invoke_id: 2,
    };
    let mut gate = Gate::new(ticket, 8, 10, 0)
        .map_err(|_| ProtocolError::InvalidMms("GI gate construction failed"))?;
    assert_eq!(gate.send_started(ticket, 1), Ok(()));
    assert_eq!(
        gate.write_result(ticket, false, 2),
        Err(BaselineIssue::GiRejected)
    );
    assert_eq!(gate.association_lost(), BaselineIssue::GiRejected);
    let mut gate = Gate::new(ticket, 8, 10, 0)
        .map_err(|_| ProtocolError::InvalidMms("GI gate construction failed"))?;
    assert_eq!(gate.send_started(ticket, 1), Ok(()));
    assert_eq!(gate.expire(10), Err(BaselineIssue::Deadline));
    assert_eq!(gate.state(), BaselineState::Invalid);
    assert_eq!(gate.association_lost(), BaselineIssue::Deadline);
    let mut gate = Gate::new(ticket, 8, 10, 0)
        .map_err(|_| ProtocolError::InvalidMms("GI gate construction failed"))?;
    gate.send_started(ticket, 5)
        .map_err(|_| ProtocolError::InvalidMms("GI send start failed"))?;
    assert_eq!(gate.expire(4), Err(BaselineIssue::ClockRegression));
    assert_eq!(gate.association_lost(), BaselineIssue::ClockRegression);
    let bytes = vector("information_report_gi_ed21");
    let report = report::decode(decode_information(&bytes)?, 3, ReportLimits::default())?;
    let mut order = Guard::new(Arc::new(active_binding(true)?), OrderLimits::default())?;
    let OrderOutcome::Plan(plan) = order.plan(&[report]) else {
        return Err(ProtocolError::InvalidMms("GI report required resync"));
    };
    let mut gate = Gate::new(ticket, 8, 10, 0)
        .map_err(|_| ProtocolError::InvalidMms("GI gate construction failed"))?;
    assert_eq!(gate.observe(19, 8, &plan, 1), Ok(Observation::Historical));
    assert_eq!(gate.state(), BaselineState::AwaitSend);
    let mut other_source = Gate::new(ticket, 8, 10, 0)
        .map_err(|_| ProtocolError::InvalidMms("GI gate construction failed"))?;
    other_source
        .send_started(ticket, 1)
        .map_err(|_| ProtocolError::InvalidMms("GI send start failed"))?;
    assert_eq!(
        other_source.observe(19, 9, &plan, 2),
        Err(BaselineIssue::WrongSource)
    );
    assert_eq!(other_source.association_lost(), BaselineIssue::WrongSource);
    Ok(())
}

#[test]
fn integrity_before_gi_and_host_rejection_never_produce_current() -> Result<(), ProtocolError> {
    let ticket = Ticket {
        association: 27,
        invoke_id: 5,
    };
    let mut gate = Gate::new(ticket, 4, 100, 0)
        .map_err(|_| ProtocolError::InvalidMms("GI gate construction failed"))?;
    gate.send_started(ticket, 1)
        .map_err(|_| ProtocolError::InvalidMms("GI send start failed"))?;
    gate.write_result(ticket, true, 2)
        .map_err(|_| ProtocolError::InvalidMms("GI write was rejected"))?;
    let mut order = Guard::new(Arc::new(active_binding(true)?), OrderLimits::default())?;
    let integrity = vector("information_report_ed21");
    let mut report = report::decode(decode_information(&integrity)?, 3, ReportLimits::default())?;
    // The independent first integrity report advertises overflow; isolate the
    // GI gate while the binding tests separately require resynchronization.
    report.buffer_overflow = Some(false);
    let OrderOutcome::Plan(plan) = order.plan(&[report]) else {
        return Err(ProtocolError::InvalidMms(
            "integrity report required resync",
        ));
    };
    assert_eq!(gate.observe(27, 4, &plan, 3), Ok(Observation::Historical));
    plan.commit();
    assert_eq!(gate.state(), BaselineState::AwaitEvidence);
    let gi = vector("information_report_gi_ed21");
    let report = report::decode(decode_information(&gi)?, 3, ReportLimits::default())?;
    let OrderOutcome::Plan(plan) = order.plan(&[report]) else {
        return Err(ProtocolError::InvalidMms("GI report required resync"));
    };
    assert!(plan.gi_coverage_candidate());
    assert_eq!(gate.observe(27, 4, &plan, 4), Ok(Observation::GiCandidate));
    plan.commit();
    assert_eq!(gate.state(), BaselineState::ReadyForHost);
    assert_eq!(
        gate.host_accepted(false, 5),
        Err(BaselineIssue::HostRejected)
    );
    assert_eq!(gate.state(), BaselineState::Invalid);
    Ok(())
}

#[test]
fn independent_urcb_gi_requires_the_same_host_baseline_gates() -> Result<(), ProtocolError> {
    let binding = Arc::new(Binding::new(
        "LLN0$RP$urcbEV1".into(),
        "SampleIEDDevice1/LLN0$dataset1".into(),
        1,
        vec![
            "SampleIEDDevice1/LLN0$ST$Mod$q".into(),
            "SampleIEDDevice1/MMXU1$ST$Mod$q".into(),
            "SampleIEDDevice1/MMXU1$CF$Mod$ctlModel".into(),
        ],
        false,
        ReportLimits::default(),
    )?);
    let mut order = Guard::new(binding, OrderLimits::default())?;
    let bytes = vector("information_report_urcb_ed21");
    let report = report::decode(decode_information(&bytes)?, 3, ReportLimits::default())?;
    let OrderOutcome::Plan(plan) = order.plan(&[report]) else {
        return Err(ProtocolError::InvalidMms(
            "independent URCB GI required resync",
        ));
    };
    assert!(plan.gi_coverage_candidate());
    let ticket = Ticket {
        association: 43,
        invoke_id: 8,
    };
    let mut gate = Gate::new(ticket, 2, 100, 0)
        .map_err(|_| ProtocolError::InvalidMms("GI gate construction failed"))?;
    assert_eq!(gate.send_started(ticket, 1), Ok(()));
    assert_eq!(gate.observe(43, 2, &plan, 2), Ok(Observation::GiCandidate));
    plan.commit();
    assert_eq!(gate.write_result(ticket, true, 3), Ok(()));
    assert_eq!(gate.state(), BaselineState::ReadyForHost);
    assert_eq!(gate.host_accepted(true, 4), Ok(()));
    assert_eq!(gate.state(), BaselineState::Current);
    Ok(())
}

#[test]
fn replayed_gi_sequence_cannot_bootstrap_a_new_request() -> Result<(), ProtocolError> {
    let binding = Arc::new(Binding::new(
        "LLN0$RP$urcbEV1".into(),
        "SampleIEDDevice1/LLN0$dataset1".into(),
        1,
        vec![
            "SampleIEDDevice1/LLN0$ST$Mod$q".into(),
            "SampleIEDDevice1/MMXU1$ST$Mod$q".into(),
            "SampleIEDDevice1/MMXU1$CF$Mod$ctlModel".into(),
        ],
        false,
        ReportLimits::default(),
    )?);
    let mut guard = Guard::new(binding, OrderLimits::default())?;
    let bytes = vector("information_report_urcb_ed21");
    let report = report::decode(decode_information(&bytes)?, 3, ReportLimits::default())?;
    let OrderOutcome::Plan(first) = guard.plan(&[report]) else {
        return Err(ProtocolError::InvalidMms(
            "initial GI report required resync",
        ));
    };
    assert!(first.gi_coverage_candidate());
    first.commit();
    let report = report::decode(decode_information(&bytes)?, 3, ReportLimits::default())?;
    let OrderOutcome::Plan(replayed) = guard.plan(&[report]) else {
        return Err(ProtocolError::InvalidMms(
            "replayed GI report required resync",
        ));
    };
    assert!(replayed
        .decisions()
        .iter()
        .all(|decision| decision.disposition == Disposition::Duplicate));
    assert!(!replayed.gi_coverage_candidate());
    let ticket = Ticket {
        association: 43,
        invoke_id: 9,
    };
    let mut gate = Gate::new(ticket, 3, 100, 0)
        .map_err(|_| ProtocolError::InvalidMms("GI gate construction failed"))?;
    assert_eq!(gate.send_started(ticket, 1), Ok(()));
    assert_eq!(
        gate.observe(43, 3, &replayed, 2),
        Ok(Observation::Historical)
    );
    replayed.commit();
    assert_eq!(gate.write_result(ticket, true, 3), Ok(()));
    assert_eq!(gate.state(), BaselineState::AwaitEvidence);
    Ok(())
}

#[test]
fn report_member_count_and_result_quotas_are_distinct_from_read_batch_limits(
) -> Result<(), ProtocolError> {
    let bytes = vector("information_report");
    let mut decode = DecodeBudget::new(BudgetLimits::default())?;
    let limits = Limits {
        max_variables: 1,
        max_report_results: 32,
        ..Limits::default()
    };
    let Pdu::Unconfirmed(information) = codec::decode(&bytes, limits, &mut decode)? else {
        return Err(ProtocolError::InvalidMms("expected report"));
    };
    assert!(matches!(
        report::decode(information, 2, ReportLimits::default()),
        Err(ProtocolError::InvalidMms(
            "inclusion bit count differs from the bound data-set size"
        ))
    ));
    let mut decode = DecodeBudget::new(BudgetLimits::default())?;
    let limits = Limits {
        max_report_results: 8,
        ..Limits::default()
    };
    assert!(matches!(
        codec::decode(&bytes, limits, &mut decode),
        Err(ProtocolError::LimitExceeded {
            resource: "MMS access results",
            limit: 8,
        })
    ));
    Ok(())
}

#[test]
fn segmented_report_fields_follow_reported_option_bit_not_sequence_number(
) -> Result<(), ProtocolError> {
    let bytes = vector("information_report");
    let mut information = decode_information(&bytes)?;
    information.results[1] =
        AccessResult::Success(Data::BitString(BitString::new(6, &[0x7b, 0xc0])?.into()));
    information
        .results
        .insert(8, AccessResult::Success(Data::Unsigned(7)));
    information
        .results
        .insert(9, AccessResult::Success(Data::Boolean(true)));
    let report = report::decode(information, 3, ReportLimits::default())?;
    assert!(report.options.segmentation);
    assert_eq!(report.sub_sequence_number, Some(7));
    assert_eq!(report.more_segments_follow, Some(true));
    assert_eq!(report.members.len(), 3);
    Ok(())
}

#[test]
fn data_references_and_invalid_report_shapes_do_not_shift_member_values(
) -> Result<(), ProtocolError> {
    let bytes = vector("information_report");
    let mut information = decode_information(&bytes)?;
    information.results[1] =
        AccessResult::Success(Data::BitString(BitString::new(6, &[0x7f, 0x80])?.into()));
    for (index, reference) in ["a", "b", "c"].into_iter().enumerate() {
        information.results.insert(
            9 + index,
            AccessResult::Success(Data::VisibleString(Cow::Borrowed(reference))),
        );
    }
    let report = report::decode(information, 3, ReportLimits::default())?;
    assert!(report.options.data_reference);
    assert_eq!(report.members[0].reference.as_deref(), Some("a"));
    assert_eq!(report.members[2].reference.as_deref(), Some("c"));
    assert!(matches!(
        report.members[2].value,
        AccessResult::Success(Data::Integer(0))
    ));

    let mut information = decode_information(&bytes)?;
    information.results.pop();
    assert!(matches!(
        report::decode(information, 3, ReportLimits::default()),
        Err(ProtocolError::InvalidMms("missing reason for inclusion"))
    ));
    let mut information = decode_information(&bytes)?;
    information
        .results
        .push(AccessResult::Success(Data::Boolean(true)));
    assert!(matches!(
        report::decode(information, 3, ReportLimits::default()),
        Err(ProtocolError::InvalidMms(
            "extra report access results after members"
        ))
    ));
    let mut information = decode_information(&bytes)?;
    information.access = VariableAccess::Named(ObjectName::Vmd(Cow::Borrowed("OTHER")));
    assert!(matches!(
        report::decode(information, 3, ReportLimits::default()),
        Err(ProtocolError::InvalidMms(
            "IEC report must use the VMD-specific RPT variable-list name"
        ))
    ));
    let mut information = decode_information(&bytes)?;
    information.results[1] =
        AccessResult::Success(Data::BitString(BitString::new(6, &[0xfb, 0x80])?.into()));
    assert!(matches!(
        report::decode(information, 3, ReportLimits::default()),
        Err(ProtocolError::InvalidMms(
            "reported OptFlds must have ten bits and a clear reserved bit"
        ))
    ));
    let mut information = decode_information(&bytes)?;
    information.results[10] = AccessResult::Failure(AccessError::AccessDenied);
    let report = report::decode(information, 3, ReportLimits::default())?;
    assert!(matches!(
        report.members[1].value,
        AccessResult::Failure(AccessError::AccessDenied)
    ));
    let raw: BitStringValue<'_> = BitString::new(1, &[0x06])?.into();
    let extended = Reason::try_from(raw)?;
    assert!(extended.general_interrogation);
    assert!(extended.unknown_set);
    Ok(())
}

#[test]
fn active_brcb_binding_rejects_overflow_identity_drift_and_reserved_entry_id(
) -> Result<(), ProtocolError> {
    let binding = active_binding(true)?;
    let first = vector("information_report");
    let mut report = report::decode(decode_information(&first)?, 3, ReportLimits::default())?;
    assert_eq!(binding.validate(&report), Err(Issue::BufferOverflow));
    report.members[0].reference = Some(Cow::Borrowed("wrong-member"));
    assert_eq!(binding.validate(&report), Err(Issue::DataReference(0)));

    let gi = vector("information_report_gi_ed2");
    let mut report = report::decode(decode_information(&gi)?, 3, ReportLimits::default())?;
    assert_eq!(binding.validate(&report), Ok(()));
    assert_eq!(
        active_binding(false)?.validate(&report),
        Err(Issue::BufferedOptionOnUrcb)
    );
    report.id = Cow::Borrowed("another-rcb");
    assert_eq!(binding.validate(&report), Err(Issue::ReportId));
    report.id = Cow::Borrowed("LLN0$RP$brcbEV1");
    report.data_set = Some(Cow::Borrowed("another-dataset"));
    assert_eq!(binding.validate(&report), Err(Issue::DataSet));
    report.data_set = Some(Cow::Borrowed("SampleIEDDevice1/LLN0$dataset1"));
    report.conf_rev = Some(2);
    assert_eq!(binding.validate(&report), Err(Issue::ConfigurationRevision));
    report.conf_rev = Some(1);
    let original_sequence = report.sequence_number;
    report.sequence_number = Some(1 << 16);
    assert_eq!(binding.validate(&report), Err(Issue::SequenceRange));
    report.sequence_number = original_sequence;
    report.entry_id = Some(Cow::Borrowed(&[0; 8]));
    assert_eq!(binding.validate(&report), Err(Issue::ZeroEntryId));
    report.entry_id = Some(Cow::Borrowed(&[1; 7]));
    assert_eq!(binding.validate(&report), Err(Issue::EntryIdWidth));
    report.entry_id = Some(Cow::Borrowed(&[1; 8]));
    assert_eq!(binding.validate(&report), Ok(()));
    report.members[0].reference = Some(Cow::Borrowed("wrong-member"));
    assert_eq!(binding.validate(&report), Err(Issue::DataReference(0)));
    report.members[0].reference = None;
    report.members[0].index = 9;
    assert_eq!(binding.validate(&report), Err(Issue::MemberCount));
    Ok(())
}

#[test]
fn binding_counts_owned_capacity_and_rejects_unknown_reason_bits() -> Result<(), ProtocolError> {
    let limits = ReportLimits {
        max_binding_bytes: 1,
        ..ReportLimits::default()
    };
    assert!(matches!(
        Binding::new("r".into(), "d".into(), 1, vec!["m".into()], true, limits,),
        Err(ProtocolError::LimitExceeded {
            resource: "report binding bytes",
            limit: 1,
        })
    ));
    assert!(Binding::new(
        "r".into(),
        "d".into(),
        0,
        vec!["m".into()],
        true,
        ReportLimits::default(),
    )
    .is_err());
    let binding = active_binding(true)?;
    let bytes = vector("information_report_gi_ed2");
    let mut report = report::decode(decode_information(&bytes)?, 3, ReportLimits::default())?;
    report.members[0]
        .reason
        .as_mut()
        .ok_or(ProtocolError::InvalidMms("missing reason"))?
        .unknown_set = true;
    assert_eq!(binding.validate(&report), Err(Issue::UnknownReason));
    Ok(())
}

#[test]
fn buffered_sequence_wrap_skips_old_values_and_rejects_half_range_ambiguity(
) -> Result<(), ProtocolError> {
    let bytes = vector("information_report_gi_ed2");
    let mut order = Guard::new(Arc::new(active_binding(true)?), OrderLimits::default())?;
    let mut report = report::decode(decode_information(&bytes)?, 3, ReportLimits::default())?;
    report.sequence_number = Some(u128::from(u16::MAX));
    assert_eq!(commit_report(&mut order, report)?, [Disposition::Use; 3]);
    let mut report = report::decode(decode_information(&bytes)?, 3, ReportLimits::default())?;
    report.sequence_number = Some(0);
    assert_eq!(commit_report(&mut order, report)?, [Disposition::Use; 3]);
    let mut report = report::decode(decode_information(&bytes)?, 3, ReportLimits::default())?;
    report.sequence_number = Some(u128::from(u16::MAX));
    assert_eq!(commit_report(&mut order, report)?, [Disposition::Older; 3]);
    assert_eq!(order.last_sequence(0), Some(0));
    let mut report = report::decode(decode_information(&bytes)?, 3, ReportLimits::default())?;
    report.sequence_number = Some(1 << 15);
    assert!(matches!(
        order.plan(&[report]),
        OrderOutcome::ResyncRequired(OrderInvalidation::AmbiguousSequence)
    ));
    assert_eq!(
        order.invalidation(),
        Some(OrderInvalidation::AmbiguousSequence)
    );
    Ok(())
}

fn urcb_report<'a>(bytes: &'a [u8], sequence: u128) -> Result<Report<'a>, ProtocolError> {
    let mut report = report::decode(decode_information(bytes)?, 3, ReportLimits::default())?;
    report.options.buffer_overflow = false;
    report.options.entry_id = false;
    report.buffer_overflow = None;
    report.entry_id = None;
    report.sequence_number = Some(sequence);
    Ok(report)
}

#[test]
fn unbuffered_sequence_width_and_uncommitted_stage_are_fail_closed() -> Result<(), ProtocolError> {
    let bytes = vector("information_report_gi_ed2");
    let binding = Arc::new(active_binding(false)?);
    assert_eq!(binding.sequence_modulus(), 1 << 8);
    assert_eq!(
        binding.validate(&urcb_report(&bytes, 1 << 8)?),
        Err(Issue::SequenceRange)
    );
    let mut order = Guard::new(Arc::clone(&binding), OrderLimits::default())?;
    assert_eq!(
        commit_report(&mut order, urcb_report(&bytes, u128::from(u8::MAX))?)?,
        [Disposition::Use; 3]
    );
    assert_eq!(
        commit_report(&mut order, urcb_report(&bytes, 0)?)?,
        [Disposition::Use; 3]
    );
    match order.plan(&[urcb_report(&bytes, 1)?]) {
        OrderOutcome::Plan(plan) => drop(plan),
        OrderOutcome::ResyncRequired(_) => {
            return Err(ProtocolError::InvalidMms("valid URCB plan was rejected"));
        }
    }
    assert_eq!(order.last_sequence(0), Some(0));
    assert_eq!(
        order.invalidation(),
        Some(OrderInvalidation::IncompleteDelivery)
    );
    assert!(matches!(
        order.plan(&[urcb_report(&bytes, 2)?]),
        OrderOutcome::ResyncRequired(OrderInvalidation::IncompleteDelivery)
    ));
    Ok(())
}

/// TISSUE 1808's indexed MMS reference syntax remains a required identity when present.
#[test]
fn indexed_data_references_bind_exact_slots_and_reject_base_only_or_other_element(
) -> Result<(), Box<dyn StdError>> {
    let bytes = vector("information_report_urcb_ed2");
    let mut decoded = report::decode(decode_information(&bytes)?, 3, ReportLimits::default())?;
    let names = [
        "PlantDomain/GGIO1$MX$Vector$mag(0)$f",
        "PlantDomain/GGIO1$MX$Vector$mag(1)$f",
        "PlantDomain/GGIO1$ST$Ind",
    ];
    decoded.id = Cow::Borrowed("ArrayEvents");
    decoded.data_set = Some(Cow::Borrowed("PlantDomain/LLN0$Events"));
    decoded.conf_rev = Some(7);
    decoded.options.data_reference = true;
    for member in &mut decoded.members {
        member.reference = Some(Cow::Borrowed(names[member.index]));
    }
    let binding = Binding::new(
        "ArrayEvents".into(),
        "PlantDomain/LLN0$Events".into(),
        7,
        names.into_iter().map(str::to_owned).collect(),
        false,
        ReportLimits::default(),
    )?;
    binding.validate(&decoded)?;
    let first = decoded
        .members
        .first_mut()
        .ok_or("report has no included members")?;
    let index = first.index;
    first.reference = Some(Cow::Borrowed("PlantDomain/GGIO1$MX$Vector$mag"));
    assert_eq!(binding.validate(&decoded), Err(Issue::DataReference(index)));
    decoded.members[0].reference = Some(Cow::Borrowed("PlantDomain/GGIO1$MX$Vector$mag(2)$f"));
    assert_eq!(binding.validate(&decoded), Err(Issue::DataReference(index)));
    Ok(())
}
