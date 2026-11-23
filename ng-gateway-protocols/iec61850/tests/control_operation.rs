//! Association-scoped control phases replayed with independent MMS reports.

use ng_proto_iec61850::{
    asn1::{DecodeBudget, Limits as BudgetLimits},
    mms::{
        codec::{self, Pdu, Response, TypeSpecification, WriteResult},
        control::{
            self,
            layout::{Checks, ControlObject, Layout, Model},
            operation::{Effect, Operation, ResultKind, SendPhase, Stage},
            ControlReport, ControlTimestamp, LastApplicationError, Origin,
        },
        data::{AccessResult, Data},
    },
};
use std::{borrow::Cow, error::Error};

type TestResult<T = ()> = Result<T, Box<dyn Error>>;

fn vector(name: &str) -> TestResult<Vec<u8>> {
    let text = include_str!("fixtures/control_peer_vectors.txt")
        .lines()
        .find_map(|line| line.strip_prefix(&format!("{name}=")))
        .ok_or("missing independent control vector")?;
    text.as_bytes()
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| -> TestResult<u8> { Ok(u8::from_str_radix(std::str::from_utf8(pair)?, 16)?) })
        .collect()
}

fn layout(index: u8, model: Model) -> TestResult<Layout> {
    let raw = vector(&format!("type_spcso{index}"))?;
    let mut budget = DecodeBudget::new(BudgetLimits::default())?;
    let Pdu::Response {
        service: Response::GetVariableAccessAttributes { specification, .. },
        ..
    } = codec::decode(&raw, codec::Limits::default(), &mut budget)?
    else {
        return Err("independent control type is not GVA".into());
    };
    let item = format!("GGIO1$CO$SPCSO{index}");
    let object = ControlObject::new("simpleIOGenericIO", &item)?;
    let (layout, value_type) = Layout::from_type(object, model, &specification)?;
    assert!(matches!(value_type, TypeSpecification::Boolean));
    Ok(layout)
}

fn report(raw: &[u8]) -> TestResult<ControlReport<'_>> {
    let mut budget = DecodeBudget::new(BudgetLimits::default())?;
    let Pdu::Unconfirmed(information) = codec::decode(raw, codec::Limits::default(), &mut budget)?
    else {
        return Err("independent control vector is not InformationReport".into());
    };
    control::classify(information)?.ok_or_else(|| "vector is an RCB report".into())
}

fn origin() -> Origin<'static> {
    Origin {
        category: 3,
        identifier: Cow::Borrowed(b"ng-gateway-lab"),
    }
}

fn checks() -> Checks {
    Checks {
        synchronism: false,
        interlocking: false,
    }
}

fn operation(
    layout: &Layout,
    control_number: Option<u8>,
    timestamp: ControlTimestamp,
) -> TestResult<Operation> {
    Ok(Operation::new(
        layout,
        &origin(),
        control_number,
        timestamp,
        false,
        checks(),
    )?)
}

fn sent(operation: &mut Operation, phase: SendPhase) -> TestResult {
    operation.granted(phase)?;
    operation.send_started(phase)?;
    operation.sent(phase)?;
    Ok(())
}

fn accepted() -> Response<'static> {
    Response::Write {
        results: vec![WriteResult::Success],
    }
}

/// A rejected SBOw has its own report and must not invalidate or impersonate Operate.
#[test]
fn select_with_value_application_error_belongs_to_the_selection_phase() -> TestResult {
    let layout = layout(4, Model::SelectEnhanced)?;
    let diagnostic = ControlReport::ApplicationError(LastApplicationError {
        object_reference: Cow::Borrowed("simpleIOGenericIO/GGIO1$CO$SPCSO4$SBOw"),
        error: 3,
        origin: origin(),
        control_number: 1,
        additional_cause: 10,
    });
    for (response, effect, stage) in [
        (
            Response::Write {
                results: vec![WriteResult::Failure(
                    ng_proto_iec61850::mms::data::AccessError::AccessDenied,
                )],
            },
            Effect::ProtocolRejected,
            Stage::Finished(ResultKind::ProtocolRejected),
        ),
        (accepted(), Effect::Indeterminate, Stage::Indeterminate),
    ] {
        let mut attempt = operation(&layout, Some(1), ControlTimestamp::Utc([0; 8]))?;
        sent(&mut attempt, SendPhase::SelectWithValue)?;
        assert!(attempt.owns_report_identity(&diagnostic));
        assert_eq!(
            attempt.observe(&diagnostic, &Data::Boolean(false))?,
            Effect::Diagnostic
        );
        assert_eq!(attempt.selection_diagnosis(), Some((3, 10)));
        assert_eq!(attempt.operate_diagnosis(), None);
        assert_eq!(attempt.cancel_diagnosis(), None);
        assert_eq!(attempt.response(&response)?, effect);
        assert_eq!(attempt.stage(), stage);
        assert!(attempt.selected_recorded().is_err());
        assert!(attempt.granted(SendPhase::Operate).is_err());
    }
    Ok(())
}

/// Delayed or foreign selection reports cannot acquire a current operation's phase.
#[test]
fn selection_diagnostics_require_exact_identity_control_number_and_open_response_phase(
) -> TestResult {
    let layout = layout(4, Model::SelectEnhanced)?;
    let mut attempt = operation(&layout, Some(1), ControlTimestamp::Utc([0; 8]))?;
    sent(&mut attempt, SendPhase::SelectWithValue)?;
    for (reference, category, identifier, number, owned) in [
        (
            "other/GGIO1$CO$SPCSO4$SBOw",
            3,
            b"ng-gateway-lab".as_slice(),
            1,
            false,
        ),
        (
            "simpleIOGenericIO/GGIO1$CO$SPCSO3$SBOw",
            3,
            b"ng-gateway-lab".as_slice(),
            1,
            false,
        ),
        (
            "simpleIOGenericIO/GGIO1$CO$SPCSO4$SBOw",
            4,
            b"ng-gateway-lab".as_slice(),
            1,
            false,
        ),
        (
            "simpleIOGenericIO/GGIO1$CO$SPCSO4$SBOw",
            3,
            b"other".as_slice(),
            1,
            false,
        ),
        (
            "simpleIOGenericIO/GGIO1$CO$SPCSO4$SBOw",
            3,
            b"ng-gateway-lab".as_slice(),
            2,
            true,
        ),
    ] {
        let diagnostic = ControlReport::ApplicationError(LastApplicationError {
            object_reference: Cow::Borrowed(reference),
            error: 3,
            origin: Origin {
                category,
                identifier: Cow::Borrowed(identifier),
            },
            control_number: number,
            additional_cause: 10,
        });
        assert_eq!(attempt.owns_report_identity(&diagnostic), owned);
        if owned {
            assert_eq!(
                attempt.observe(&diagnostic, &Data::Boolean(false))?,
                Effect::UncorrelatedDiagnostic
            );
        } else {
            assert!(attempt.observe(&diagnostic, &Data::Boolean(false)).is_err());
        }
        assert_eq!(
            attempt.stage(),
            Stage::AwaitResponse(SendPhase::SelectWithValue)
        );
        assert_eq!(attempt.selection_diagnosis(), None);
    }
    assert_eq!(attempt.response(&accepted())?, Effect::Selected);
    attempt.selected_recorded()?;
    sent(&mut attempt, SendPhase::Operate)?;
    let diagnostic = ControlReport::ApplicationError(LastApplicationError {
        object_reference: Cow::Borrowed("simpleIOGenericIO/GGIO1$CO$SPCSO4$SBOw"),
        error: 3,
        origin: origin(),
        control_number: 1,
        additional_cause: 10,
    });
    assert!(attempt.observe(&diagnostic, &Data::Boolean(false)).is_err());
    assert_eq!(attempt.operate_diagnosis(), None);
    Ok(())
}

/// Duplicate diagnoses are harmless; changing facts or arriving after the response is invalid.
#[test]
fn selection_diagnosis_is_stable_only_before_its_write_response() -> TestResult {
    let layout = layout(4, Model::SelectEnhanced)?;
    let diagnosis = |error, additional_cause| {
        ControlReport::ApplicationError(LastApplicationError {
            object_reference: Cow::Borrowed("simpleIOGenericIO/GGIO1$CO$SPCSO4$SBOw"),
            error,
            origin: origin(),
            control_number: 1,
            additional_cause,
        })
    };
    let mut attempt = operation(&layout, Some(1), ControlTimestamp::Utc([0; 8]))?;
    assert!(attempt
        .observe(&diagnosis(3, 10), &Data::Boolean(false))
        .is_err());
    attempt.granted(SendPhase::SelectWithValue)?;
    attempt.send_started(SendPhase::SelectWithValue)?;
    for _ in 0..2 {
        assert_eq!(
            attempt.observe(&diagnosis(3, 10), &Data::Boolean(false))?,
            Effect::Diagnostic
        );
    }
    attempt.sent(SendPhase::SelectWithValue)?;
    assert!(attempt
        .observe(&diagnosis(3, 11), &Data::Boolean(false))
        .is_err());
    assert_eq!(attempt.stage(), Stage::Indeterminate);
    assert_eq!(attempt.selection_diagnosis(), Some((3, 10)));
    assert!(attempt.granted(SendPhase::Operate).is_err());
    let mut finished = operation(&layout, Some(1), ControlTimestamp::Utc([0; 8]))?;
    sent(&mut finished, SendPhase::SelectWithValue)?;
    assert_eq!(
        finished.observe(&diagnosis(3, 10), &Data::Boolean(false))?,
        Effect::Diagnostic
    );
    assert_eq!(finished.service_rejected()?, Effect::ProtocolRejected);
    assert!(finished
        .observe(&diagnosis(3, 10), &Data::Boolean(false))
        .is_err());
    assert_eq!(
        finished.stage(),
        Stage::Finished(ResultKind::ProtocolRejected)
    );
    Ok(())
}

#[test]
fn normal_direct_acceptance_is_a_service_result_only() -> TestResult {
    let layout = layout(1, Model::DirectNormal)?;
    let mut attempt = operation(&layout, Some(1), ControlTimestamp::Utc([0; 8]))?;
    assert_eq!(attempt.stage(), Stage::AwaitGrant(SendPhase::Operate));
    assert!(attempt.send_started(SendPhase::Operate).is_err());
    sent(&mut attempt, SendPhase::Operate)?;
    assert_eq!(attempt.response(&accepted())?, Effect::ServiceAccepted);
    assert_eq!(
        attempt.stage(),
        Stage::Finished(ResultKind::ServiceAccepted)
    );
    assert_eq!(attempt.lost(false), Effect::Unchanged);
    assert!(attempt.granted(SendPhase::Operate).is_err());
    Ok(())
}

#[test]
fn normal_negative_response_does_not_require_last_application_error() -> TestResult {
    let layout = layout(1, Model::DirectNormal)?;
    let mut attempt = operation(&layout, Some(1), ControlTimestamp::Utc([0; 8]))?;
    sent(&mut attempt, SendPhase::Operate)?;
    let rejected = Response::Write {
        results: vec![WriteResult::Failure(
            ng_proto_iec61850::mms::data::AccessError::AccessDenied,
        )],
    };
    assert_eq!(attempt.response(&rejected)?, Effect::ProtocolRejected);
    assert_eq!(attempt.operate_diagnosis(), None);
    assert_eq!(
        attempt.stage(),
        Stage::Finished(ResultKind::ProtocolRejected)
    );
    Ok(())
}

#[test]
fn normal_sbo_selection_requires_persistence_before_operate_or_cancel() -> TestResult {
    let layout = layout(2, Model::SelectNormal)?;
    let mut attempt = operation(&layout, Some(1), ControlTimestamp::Utc([0; 8]))?;
    sent(&mut attempt, SendPhase::Select)?;
    let selected = Response::Read {
        access: None,
        results: vec![AccessResult::Success(Data::VisibleString(Cow::Borrowed(
            "simpleIOGenericIO/GGIO1$CO$SPCSO2",
        )))],
    };
    assert_eq!(attempt.response(&selected)?, Effect::Selected);
    assert_eq!(attempt.stage(), Stage::SelectedAwaitRecord);
    assert!(attempt.granted(SendPhase::Operate).is_err());
    attempt.selected_recorded()?;
    attempt.request_cancel()?;
    sent(&mut attempt, SendPhase::Cancel)?;
    assert_eq!(attempt.response(&accepted())?, Effect::SelectionCancelled);
    assert_eq!(
        attempt.stage(),
        Stage::Finished(ResultKind::SelectionCancelled)
    );

    let mut rejected = operation(&layout, Some(1), ControlTimestamp::Utc([0; 8]))?;
    sent(&mut rejected, SendPhase::Select)?;
    let empty = Response::Read {
        access: None,
        results: vec![AccessResult::Success(Data::VisibleString(Cow::Borrowed(
            "",
        )))],
    };
    assert_eq!(rejected.response(&empty)?, Effect::ProtocolRejected);
    assert!(rejected.selected_recorded().is_err());
    Ok(())
}

#[test]
fn operate_many_requires_a_new_cancel_grant_after_its_recorded_result() -> TestResult {
    let layout = layout(2, Model::SelectNormal)?;
    let mut attempt = operation(&layout, Some(1), ControlTimestamp::Utc([0; 8]))?;
    sent(&mut attempt, SendPhase::Select)?;
    let selected = Response::Read {
        access: None,
        results: vec![AccessResult::Success(Data::VisibleString(Cow::Borrowed(
            "simpleIOGenericIO/GGIO1$CO$SPCSO2",
        )))],
    };
    assert_eq!(attempt.response(&selected)?, Effect::Selected);
    attempt.selected_recorded()?;
    assert!(attempt.request_release_after_operate().is_err());
    sent(&mut attempt, SendPhase::Operate)?;
    assert_eq!(attempt.response(&accepted())?, Effect::ServiceAccepted);
    attempt.request_release_after_operate()?;
    assert_eq!(attempt.stage(), Stage::AwaitGrant(SendPhase::Cancel));
    assert!(attempt.send_started(SendPhase::Cancel).is_err());
    sent(&mut attempt, SendPhase::Cancel)?;
    assert_eq!(attempt.response(&accepted())?, Effect::SelectionCancelled);
    Ok(())
}

#[test]
fn enhanced_early_termination_waits_for_service_and_durable_acceptance() -> TestResult {
    let raw = vector("positive_direct_enhanced_ed2")?;
    let report = report(&raw)?;
    let ControlReport::CommandTermination { operate, .. } = &report else {
        return Err("positive vector is not CommandTermination".into());
    };
    let layout = layout(3, Model::DirectEnhanced)?;
    let mut attempt = operation(&layout, operate.control_number, operate.timestamp)?;
    attempt.granted(SendPhase::Operate)?;
    attempt.send_started(SendPhase::Operate)?;
    assert_eq!(
        attempt.observe(&report, &Data::Boolean(true))?,
        Effect::BufferedTermination
    );
    attempt.sent(SendPhase::Operate)?;
    assert_eq!(attempt.response(&accepted())?, Effect::AwaitingTermination);
    assert_eq!(attempt.stage(), Stage::AcceptedAwaitRecord);
    assert_eq!(
        attempt.accepted_recorded()?,
        Effect::Terminated { succeeded: true }
    );
    assert_eq!(
        attempt.stage(),
        Stage::Finished(ResultKind::ProtocolSucceeded)
    );
    assert_eq!(
        attempt.observe(&report, &Data::Boolean(true))?,
        Effect::DuplicateTermination
    );
    Ok(())
}

#[test]
fn enhanced_sbo_negative_termination_remains_distinct_from_write_acceptance() -> TestResult {
    let raw = vector("negative_sbo_enhanced_ed2")?;
    let report = report(&raw)?;
    let ControlReport::CommandTermination { operate, .. } = &report else {
        return Err("negative vector is not CommandTermination".into());
    };
    let layout = layout(4, Model::SelectEnhanced)?;
    let mut attempt = operation(&layout, operate.control_number, operate.timestamp)?;
    sent(&mut attempt, SendPhase::SelectWithValue)?;
    assert_eq!(attempt.response(&accepted())?, Effect::Selected);
    attempt.selected_recorded()?;
    sent(&mut attempt, SendPhase::Operate)?;
    assert_eq!(attempt.response(&accepted())?, Effect::AwaitingTermination);
    assert_eq!(attempt.accepted_recorded()?, Effect::AwaitingTermination);
    assert_eq!(
        attempt.observe(&report, &Data::Boolean(false))?,
        Effect::Terminated { succeeded: false }
    );
    assert_eq!(
        attempt.stage(),
        Stage::Finished(ResultKind::ProtocolRejected)
    );
    attempt.request_release_after_operate()?;
    sent(&mut attempt, SendPhase::Cancel)?;
    assert_eq!(attempt.response(&accepted())?, Effect::SelectionCancelled);
    Ok(())
}

#[test]
fn last_application_error_precedes_a_definite_negative_service_response() -> TestResult {
    let raw = vector("negative_direct_response_ed2")?;
    let report = report(&raw)?;
    let ControlReport::ApplicationError(error) = &report else {
        return Err("negative vector lacks LastApplError".into());
    };
    let layout = layout(3, Model::DirectEnhanced)?;
    let mut attempt = operation(
        &layout,
        Some(error.control_number),
        ControlTimestamp::Utc([0; 8]),
    )?;
    sent(&mut attempt, SendPhase::Operate)?;
    assert_eq!(
        attempt.observe(&report, &Data::Boolean(false))?,
        Effect::Diagnostic
    );
    assert_eq!(attempt.operate_diagnosis(), Some((3, 10)));
    let rejected = Response::Write {
        results: vec![WriteResult::Failure(
            ng_proto_iec61850::mms::data::AccessError::AccessDenied,
        )],
    };
    assert_eq!(attempt.response(&rejected)?, Effect::ProtocolRejected);
    assert_eq!(
        attempt.stage(),
        Stage::Finished(ResultKind::ProtocolRejected)
    );
    let mut late = operation(
        &layout,
        Some(error.control_number),
        ControlTimestamp::Utc([0; 8]),
    )?;
    sent(&mut late, SendPhase::Operate)?;
    assert_eq!(late.response(&rejected)?, Effect::ProtocolRejected);
    assert_eq!(
        late.observe(&report, &Data::Boolean(false))?,
        Effect::Diagnostic
    );
    assert_eq!(late.stage(), Stage::Finished(ResultKind::ProtocolRejected));
    Ok(())
}

#[test]
fn sent_disconnect_is_indeterminate_and_late_termination_never_replays() -> TestResult {
    let raw = vector("positive_direct_enhanced_ed2")?;
    let report = report(&raw)?;
    let ControlReport::CommandTermination { operate, .. } = &report else {
        return Err("positive vector is not CommandTermination".into());
    };
    let layout = layout(3, Model::DirectEnhanced)?;
    let mut attempt = operation(&layout, operate.control_number, operate.timestamp)?;
    attempt.granted(SendPhase::Operate)?;
    attempt.send_started(SendPhase::Operate)?;
    assert_eq!(attempt.lost(false), Effect::Indeterminate);
    assert_eq!(attempt.stage(), Stage::Indeterminate);
    assert!(attempt.granted(SendPhase::Operate).is_err());
    assert_eq!(
        attempt.observe(&report, &Data::Boolean(true))?,
        Effect::LateTermination { succeeded: true }
    );
    assert_eq!(attempt.stage(), Stage::Indeterminate);
    assert_eq!(attempt.lost(false), Effect::Indeterminate);
    Ok(())
}

#[test]
fn a_termination_with_another_timestamp_cannot_complete_this_intent() -> TestResult {
    let raw = vector("positive_direct_enhanced_ed2")?;
    let report = report(&raw)?;
    let ControlReport::CommandTermination { operate, .. } = &report else {
        return Err("positive vector is not CommandTermination".into());
    };
    let layout = layout(3, Model::DirectEnhanced)?;
    let another_time = match operate.timestamp {
        ControlTimestamp::Utc(mut time) => {
            time[0] ^= 1;
            ControlTimestamp::Utc(time)
        }
        ControlTimestamp::Binary(mut time) => {
            time[0] ^= 1;
            ControlTimestamp::Binary(time)
        }
    };
    let mut attempt = operation(&layout, operate.control_number, another_time)?;
    sent(&mut attempt, SendPhase::Operate)?;
    assert!(attempt.observe(&report, &Data::Boolean(true)).is_err());
    assert_eq!(attempt.stage(), Stage::AwaitResponse(SendPhase::Operate));
    assert_eq!(attempt.lost(true), Effect::Indeterminate);
    Ok(())
}

#[test]
fn unissued_and_cancel_rejected_have_distinct_outcomes() -> TestResult {
    let direct_layout = layout(3, Model::DirectEnhanced)?;
    let mut unissued = operation(&direct_layout, Some(1), ControlTimestamp::Utc([0; 8]))?;
    unissued.granted(SendPhase::Operate)?;
    assert_eq!(unissued.lost(false), Effect::LocalFailure);
    assert_eq!(unissued.stage(), Stage::LocalFailure);

    let layout = layout(2, Model::SelectNormal)?;
    let mut selected = operation(&layout, Some(1), ControlTimestamp::Utc([0; 8]))?;
    sent(&mut selected, SendPhase::Select)?;
    let response = Response::Read {
        access: None,
        results: vec![AccessResult::Success(Data::VisibleString(Cow::Borrowed(
            "simpleIOGenericIO/GGIO1$CO$SPCSO2",
        )))],
    };
    assert_eq!(selected.response(&response)?, Effect::Selected);
    selected.selected_recorded()?;
    selected.request_cancel()?;
    sent(&mut selected, SendPhase::Cancel)?;
    let refused = Response::Write {
        results: vec![WriteResult::Failure(
            ng_proto_iec61850::mms::data::AccessError::AccessDenied,
        )],
    };
    assert_eq!(selected.response(&refused)?, Effect::CancelRejected);
    assert_eq!(selected.stage(), Stage::Indeterminate);
    Ok(())
}

#[test]
fn a_cancelled_selection_cannot_claim_a_stale_command_termination() -> TestResult {
    let raw = vector("negative_sbo_enhanced_ed2")?;
    let report = report(&raw)?;
    let ControlReport::CommandTermination { operate, .. } = &report else {
        return Err("negative vector is not CommandTermination".into());
    };
    let layout = layout(4, Model::SelectEnhanced)?;
    let mut attempt = operation(&layout, operate.control_number, operate.timestamp)?;
    sent(&mut attempt, SendPhase::SelectWithValue)?;
    assert_eq!(attempt.response(&accepted())?, Effect::Selected);
    attempt.selected_recorded()?;
    attempt.request_cancel()?;
    sent(&mut attempt, SendPhase::Cancel)?;
    assert_eq!(attempt.service_rejected()?, Effect::CancelRejected);
    assert!(attempt.observe(&report, &Data::Boolean(false)).is_err());
    assert_eq!(attempt.stage(), Stage::Indeterminate);
    Ok(())
}

#[test]
fn cancel_last_application_error_stays_with_cancel_and_cannot_prove_release() -> TestResult {
    let layout = layout(2, Model::SelectNormal)?;
    let selected = Response::Read {
        access: None,
        results: vec![AccessResult::Success(Data::VisibleString(Cow::Borrowed(
            "simpleIOGenericIO/GGIO1$CO$SPCSO2",
        )))],
    };
    let diagnostic = ControlReport::ApplicationError(LastApplicationError {
        object_reference: Cow::Borrowed("simpleIOGenericIO/GGIO1$CO$SPCSO2$Cancel"),
        error: 0,
        origin: origin(),
        control_number: 1,
        additional_cause: 10,
    });
    for (response, expected) in [
        (
            Response::Write {
                results: vec![WriteResult::Failure(
                    ng_proto_iec61850::mms::data::AccessError::TemporarilyUnavailable,
                )],
            },
            Effect::CancelRejected,
        ),
        (accepted(), Effect::Indeterminate),
    ] {
        let mut attempt = operation(&layout, Some(1), ControlTimestamp::Utc([0; 8]))?;
        sent(&mut attempt, SendPhase::Select)?;
        assert_eq!(attempt.response(&selected)?, Effect::Selected);
        attempt.selected_recorded()?;
        sent(&mut attempt, SendPhase::Operate)?;
        assert_eq!(attempt.response(&accepted())?, Effect::ServiceAccepted);
        attempt.request_release_after_operate()?;
        sent(&mut attempt, SendPhase::Cancel)?;
        assert_eq!(
            attempt.observe(&diagnostic, &Data::Boolean(true))?,
            Effect::Diagnostic
        );
        assert_eq!(attempt.operate_diagnosis(), None);
        assert_eq!(attempt.cancel_diagnosis(), Some((0, 10)));
        assert_eq!(attempt.response(&response)?, expected);
        assert_eq!(attempt.stage(), Stage::Indeterminate);
    }
    Ok(())
}

#[test]
fn cancel_diagnostic_after_its_write_response_is_a_mapping_violation() -> TestResult {
    let layout = layout(2, Model::SelectNormal)?;
    let selected = Response::Read {
        access: None,
        results: vec![AccessResult::Success(Data::VisibleString(Cow::Borrowed(
            "simpleIOGenericIO/GGIO1$CO$SPCSO2",
        )))],
    };
    let diagnostic = ControlReport::ApplicationError(LastApplicationError {
        object_reference: Cow::Borrowed("simpleIOGenericIO/GGIO1$CO$SPCSO2$Cancel"),
        error: 0,
        origin: origin(),
        control_number: 1,
        additional_cause: 10,
    });
    for (response, effect, stage) in [
        (
            Response::Write {
                results: vec![WriteResult::Failure(
                    ng_proto_iec61850::mms::data::AccessError::TemporarilyUnavailable,
                )],
            },
            Effect::CancelRejected,
            Stage::Indeterminate,
        ),
        (
            accepted(),
            Effect::SelectionCancelled,
            Stage::Finished(ResultKind::SelectionCancelled),
        ),
    ] {
        let mut attempt = operation(&layout, Some(1), ControlTimestamp::Utc([0; 8]))?;
        sent(&mut attempt, SendPhase::Select)?;
        assert_eq!(attempt.response(&selected)?, Effect::Selected);
        attempt.selected_recorded()?;
        attempt.request_cancel()?;
        sent(&mut attempt, SendPhase::Cancel)?;
        assert_eq!(attempt.response(&response)?, effect);
        assert_eq!(attempt.stage(), stage);
        assert!(attempt.observe(&diagnostic, &Data::Boolean(true)).is_err());
        assert_eq!(attempt.cancel_diagnosis(), None);
        assert_eq!(attempt.stage(), stage);
    }
    Ok(())
}
