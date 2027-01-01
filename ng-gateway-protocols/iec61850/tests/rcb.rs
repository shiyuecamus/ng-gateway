use codec::Limits;
use ng_proto_iec61850::{
    asn1::{BitStringValue, DecodeBudget, Limits as BudgetLimits},
    ber::BitString,
    error::ProtocolError,
    mms::{
        codec::{self, Pdu, Response, TypeComponent, TypeSpecification},
        data::{AccessResult, Data},
        report::{
            activation::{Action, Activation, Issue, Phase, Policy},
            binding::Binding,
            rcb::{Kind, Layout},
            Limits as ReportLimits, ReportedOptions,
        },
    },
};
use std::{borrow::Cow, error::Error, str as std_str, sync::Arc};

const CAPTURE: &str = include_str!("fixtures/mms_peer_r1_vectors.txt");

fn vector(name: &str) -> Vec<u8> {
    let encoded = CAPTURE
        .lines()
        .find_map(|line| line.strip_prefix(&format!("{name}=")))
        .expect("independent RCB fixture exists");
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

fn decode(bytes: &[u8]) -> Result<Pdu<'_>, ProtocolError> {
    let mut budget = DecodeBudget::new(BudgetLimits::default())?;
    codec::decode(bytes, Limits::default(), &mut budget)
}

fn read_value(bytes: &[u8]) -> Result<Data<'_>, ProtocolError> {
    let Pdu::Response {
        service: Response::Read { results, .. },
        ..
    } = decode(bytes)?
    else {
        return Err(ProtocolError::InvalidMms("expected RCB Read response"));
    };
    let mut results = results.into_iter();
    let Some(AccessResult::Success(value)) = results.next() else {
        return Err(ProtocolError::InvalidMms("RCB Read returned no structure"));
    };
    if results.next().is_some() {
        return Err(ProtocolError::InvalidMms(
            "RCB Read returned multiple values",
        ));
    }
    Ok(value)
}

#[test]
fn independent_edition_rcb_types_and_values_use_named_optional_fields() -> Result<(), ProtocolError>
{
    for (edition, has_reservation_time) in [("ed1", false), ("ed2", true), ("ed21", true)] {
        let attributes = vector(&format!("rcb_attributes_{edition}_response"));
        let Pdu::Response {
            service: Response::GetVariableAccessAttributes { specification, .. },
            ..
        } = decode(&attributes)?
        else {
            return Err(ProtocolError::InvalidMms("expected RCB type response"));
        };
        let layout = Layout::from_type(Kind::Buffered, &specification)?;
        assert_eq!(layout.has_reservation_time(), has_reservation_time);
        assert!(!layout.has_owner());
        let read = vector(&format!("rcb_read_{edition}_response"));
        let Pdu::Response {
            service: Response::Read { results, .. },
            ..
        } = decode(&read)?
        else {
            return Err(ProtocolError::InvalidMms("expected RCB Read response"));
        };
        let [AccessResult::Success(value)] = results.as_slice() else {
            return Err(ProtocolError::InvalidMms("RCB Read returned no structure"));
        };
        let state = layout.read(value)?;
        assert_eq!(state.kind, Kind::Buffered);
        assert_eq!(state.report_id, "LLN0$RP$brcbEV1");
        assert_eq!(state.data_set, "SampleIEDDevice1/LLN0$dataset1");
        assert_eq!(state.conf_rev, 1);
        assert!(!state.enabled);
        assert_eq!(state.sequence_number, 0);
        assert!(state.triggers.general_interrogation);
        assert_eq!(state.entry_id.map(<[u8]>::len), Some(8));
        assert_eq!(
            state.reservation_time_seconds,
            has_reservation_time.then_some(0)
        );
        assert!(state.owner.is_none());
        state.validate_reporting_options()?;
    }
    Ok(())
}

#[test]
fn independent_edition_urcb_types_and_values_use_unbuffered_contract() -> Result<(), ProtocolError>
{
    for edition in ["ed1", "ed2", "ed21"] {
        let attributes = vector(&format!("urcb_attributes_{edition}_response"));
        let Pdu::Response {
            service: Response::GetVariableAccessAttributes { specification, .. },
            ..
        } = decode(&attributes)?
        else {
            return Err(ProtocolError::InvalidMms("expected URCB type response"));
        };
        let layout = Layout::from_type(Kind::Unbuffered, &specification)?;
        assert!(!layout.has_reservation_time());
        assert!(!layout.has_owner());
        let read = vector(&format!("urcb_read_{edition}_response"));
        let Pdu::Response {
            service: Response::Read { results, .. },
            ..
        } = decode(&read)?
        else {
            return Err(ProtocolError::InvalidMms("expected URCB Read response"));
        };
        let [AccessResult::Success(value)] = results.as_slice() else {
            return Err(ProtocolError::InvalidMms("URCB Read returned no structure"));
        };
        let state = layout.read(value)?;
        assert_eq!(state.kind, Kind::Unbuffered);
        assert_eq!(state.report_id, "LLN0$RP$urcbEV1");
        assert_eq!(state.data_set, "SampleIEDDevice1/LLN0$dataset1");
        assert_eq!(state.conf_rev, 1);
        assert!(!state.enabled);
        assert_eq!(state.reservation, Some(false));
        assert_eq!(state.sequence_number, 0);
        assert!(state.triggers.general_interrogation);
        assert!(state.entry_id.is_none());
        assert!(state.reservation_time_seconds.is_none());
        state.validate_reporting_options()?;
    }
    Ok(())
}

#[test]
fn report_segmentation_readback_does_not_change_the_rcb_configuration() -> Result<(), ProtocolError>
{
    for (name, kind) in [("rcb", Kind::Buffered), ("urcb", Kind::Unbuffered)] {
        let attributes = vector(&format!("{name}_attributes_ed2_response"));
        let Pdu::Response {
            service: Response::GetVariableAccessAttributes { specification, .. },
            ..
        } = decode(&attributes)?
        else {
            return Err(ProtocolError::InvalidMms("expected RCB type response"));
        };
        let layout = Layout::from_type(kind, &specification)?;
        let TypeSpecification::Structure { components, .. } = &specification else {
            return Err(ProtocolError::InvalidMms("expected RCB type structure"));
        };
        let slot = components
            .iter()
            .position(|component| component.name.as_deref() == Some("OptFlds"))
            .ok_or(ProtocolError::InvalidMms("missing RCB OptFlds"))?;
        let read = vector(&format!("{name}_read_ed2_response"));
        let original = read_value(&read)?;
        let state = layout.read(&original)?;
        let Data::Structure(mut values) = read_value(&read)? else {
            return Err(ProtocolError::InvalidMms("expected RCB value structure"));
        };
        let Data::BitString(bits) = &values[slot] else {
            return Err(ProtocolError::InvalidMms("expected RCB OptFlds bits"));
        };
        let decoded = bits.as_bits()?;
        let [first, second] = decoded.bytes() else {
            return Err(ProtocolError::InvalidMms("expected two OptFlds octets"));
        };
        let unused_bits = decoded.unused_bits();
        let first = *first;
        let reported = [first, *second | 0x40];
        let bits = BitStringValue::from(BitString::new(unused_bits, &reported)?);
        assert!(ReportedOptions::try_from(bits.clone())?.segmentation);
        values[slot] = Data::BitString(bits);
        let observed = Data::Structure(values);
        let observed = layout.read(&observed)?;
        assert_eq!(observed.options, state.options);
        assert!(observed.configuration_matches(&state));
        observed.validate_reporting_options()?;

        let reserved = [first | 0x80, reported[1]];
        let Data::Structure(mut values) = read_value(&read)? else {
            return Err(ProtocolError::InvalidMms("expected RCB value structure"));
        };
        values[slot] = Data::BitString(BitStringValue::from(BitString::new(
            unused_bits,
            &reserved,
        )?));
        assert!(layout.read(&Data::Structure(values)).is_err());
    }
    Ok(())
}

#[test]
fn urcb_rejects_buffered_fields_and_wrong_sequence_width() -> Result<(), ProtocolError> {
    let attributes = vector("urcb_attributes_ed21_response");
    let Pdu::Response {
        service: Response::GetVariableAccessAttributes {
            mut specification, ..
        },
        ..
    } = decode(&attributes)?
    else {
        return Err(ProtocolError::InvalidMms("expected URCB type response"));
    };
    let TypeSpecification::Structure { components, .. } = &mut specification else {
        return Err(ProtocolError::InvalidMms("expected URCB structure type"));
    };
    let sequence = components
        .iter_mut()
        .find(|component| component.name.as_deref() == Some("SqNum"))
        .ok_or(ProtocolError::InvalidMms("missing independent SqNum"))?;
    sequence.specification = TypeSpecification::Unsigned(16);
    assert!(matches!(
        Layout::from_type(Kind::Unbuffered, &specification),
        Err(ProtocolError::InvalidMms(
            "RCB field has an unsupported type or kind"
        ))
    ));
    let TypeSpecification::Structure { components, .. } = &mut specification else {
        return Err(ProtocolError::InvalidMms("expected URCB structure type"));
    };
    let sequence = components
        .iter_mut()
        .find(|component| component.name.as_deref() == Some("SqNum"))
        .ok_or(ProtocolError::InvalidMms("missing independent SqNum"))?;
    sequence.specification = TypeSpecification::Unsigned(8);
    components.push(TypeComponent {
        name: Some(Cow::Borrowed("EntryID")),
        specification: TypeSpecification::OctetString(8),
    });
    assert!(matches!(
        Layout::from_type(Kind::Unbuffered, &specification),
        Err(ProtocolError::InvalidMms(
            "RCB field has an unsupported type or kind"
        ))
    ));
    Ok(())
}

#[test]
fn corrected_signed_reservation_and_optional_owner_are_strictly_typed() -> Result<(), ProtocolError>
{
    let attributes = vector("rcb_attributes_ed2_response");
    let Pdu::Response {
        service: Response::GetVariableAccessAttributes {
            mut specification, ..
        },
        ..
    } = decode(&attributes)?
    else {
        return Err(ProtocolError::InvalidMms("expected RCB type response"));
    };
    {
        let TypeSpecification::Structure { components, .. } = &mut specification else {
            return Err(ProtocolError::InvalidMms("expected RCB structure type"));
        };
        let reservation = components
            .iter_mut()
            .find(|component| component.name.as_deref() == Some("ResvTms"))
            .ok_or(ProtocolError::InvalidMms("missing independent ResvTms"))?;
        reservation.specification = TypeSpecification::Unsigned(16);
    }
    assert!(matches!(
        Layout::from_type(Kind::Buffered, &specification),
        Err(ProtocolError::InvalidMms(
            "RCB field has an unsupported type or kind"
        ))
    ));
    let TypeSpecification::Structure { components, .. } = &mut specification else {
        return Err(ProtocolError::InvalidMms("expected RCB structure type"));
    };
    let reservation = components
        .iter_mut()
        .find(|component| component.name.as_deref() == Some("ResvTms"))
        .ok_or(ProtocolError::InvalidMms("missing independent ResvTms"))?;
    reservation.specification = TypeSpecification::Integer(16);
    components.push(TypeComponent {
        name: Some(Cow::Borrowed("Owner")),
        specification: TypeSpecification::OctetString(-64),
    });
    let layout = Layout::from_type(Kind::Buffered, &specification)?;
    assert!(layout.has_owner());
    let read = vector("rcb_read_ed2_response");
    let Pdu::Response {
        service: Response::Read { mut results, .. },
        ..
    } = decode(&read)?
    else {
        return Err(ProtocolError::InvalidMms("expected RCB Read response"));
    };
    let [AccessResult::Success(Data::Structure(values))] = results.as_mut_slice() else {
        return Err(ProtocolError::InvalidMms("expected RCB structure value"));
    };
    values.push(Data::OctetString(Cow::Borrowed(&[127, 0, 0, 1])));
    let state = layout.read(match &results[0] {
        AccessResult::Success(value) => value,
        _ => return Err(ProtocolError::InvalidMms("missing RCB value")),
    })?;
    assert_eq!(state.owner, Some(&[127, 0, 0, 1][..]));
    assert_eq!(state.reservation_time_seconds, Some(0));
    Ok(())
}

fn binding(buffered: bool, report_id: &str) -> Result<Arc<Binding>, ProtocolError> {
    Ok(Arc::new(Binding::new(
        report_id.into(),
        "SampleIEDDevice1/LLN0$dataset1".into(),
        1,
        vec![
            "SampleIEDDevice1/LLN0$ST$Mod$q".into(),
            "SampleIEDDevice1/MMXU1$ST$Mod$q".into(),
            "SampleIEDDevice1/MMXU1$CF$Mod$ctlModel".into(),
        ],
        buffered,
        ReportLimits::default(),
    )?))
}

#[test]
fn independent_editions_require_exact_reservation_anchor_and_enable_sequence(
) -> Result<(), Box<dyn Error>> {
    for edition in ["ed1", "ed2", "ed21"] {
        let attributes = vector(&format!("rcb_attributes_{edition}_response"));
        let Pdu::Response {
            service: Response::GetVariableAccessAttributes { specification, .. },
            ..
        } = decode(&attributes)?
        else {
            return Err("expected independent BRCB type".into());
        };
        let layout = Layout::from_type(Kind::Buffered, &specification)?;
        let read = vector(&format!("rcb_lifecycle_initial_{edition}_response"));
        let initial_value = read_value(&read)?;
        let state = layout.read(&initial_value)?;
        let policy = if edition == "ed1" {
            Policy::BrImplicitNoReservationField
        } else {
            Policy::BrTimed { seconds: 60 }
        };
        let mut activation = Activation::new(binding(true, "LLN0$RP$brcbEV1")?, &state, policy)?;
        assert_eq!(activation.binding().report_id(), "LLN0$RP$brcbEV1");
        if edition != "ed1" {
            assert_eq!(activation.next_action()?, Some(Action::WriteResvTms(60)));
            assert_eq!(activation.phase(), Phase::AwaitReservation);
            assert_eq!(activation.next_action()?, None);
            activation.write_result(true)?;
        }
        let reserved = vector(&format!("rcb_reserved_{edition}_response"));
        let reserved_value = read_value(&reserved)?;
        let reserved_state = layout.read(&reserved_value)?;
        assert_eq!(
            reserved_state.reservation_time_seconds,
            (edition != "ed1").then_some(60)
        );
        let anchor: [u8; 8] = state.entry_id.ok_or("missing EntryID")?.try_into()?;
        assert_eq!(
            activation.next_action()?,
            Some(Action::WriteEntryId(anchor))
        );
        activation.write_result(true)?;
        assert_eq!(activation.next_action()?, Some(Action::ReadRcb));
        assert_eq!(activation.phase(), Phase::AwaitStateReadback);
        let anchored = vector(&format!("rcb_anchored_{edition}_response"));
        let anchored_value = read_value(&anchored)?;
        let anchored_state = layout.read(&anchored_value)?;
        activation.readback(&anchored_state)?;
        assert_eq!(activation.next_action()?, Some(Action::WriteRptEna(true)));
        activation.write_result(true)?;
        assert_eq!(activation.next_action()?, Some(Action::ReadRcb));
        let enabled = vector(&format!("rcb_enabled_{edition}_response"));
        let enabled_value = read_value(&enabled)?;
        let enabled_state = layout.read(&enabled_value)?;
        activation.readback(&enabled_state)?;
        assert_eq!(activation.phase(), Phase::EnabledWithoutBaseline);
        assert_eq!(activation.next_action()?, None);
        activation.live_readback(&enabled_state)?;
        let mut drifted = enabled_state;
        match edition {
            "ed1" => drifted.enabled = false,
            "ed2" => drifted.conf_rev += 1,
            "ed21" => drifted.triggers.quality_change = !drifted.triggers.quality_change,
            _ => return Err("unexpected RCB edition".into()),
        }
        assert!(activation.live_readback(&drifted).is_err());
    }
    for edition in ["ed1", "ed2", "ed21"] {
        let attributes = vector(&format!("urcb_attributes_{edition}_response"));
        let Pdu::Response {
            service: Response::GetVariableAccessAttributes { specification, .. },
            ..
        } = decode(&attributes)?
        else {
            return Err("expected independent URCB type".into());
        };
        let layout = Layout::from_type(Kind::Unbuffered, &specification)?;
        let read = vector(&format!("urcb_lifecycle_initial_{edition}_response"));
        let initial_value = read_value(&read)?;
        let state = layout.read(&initial_value)?;
        let mut activation = Activation::new(
            binding(false, "LLN0$RP$urcbEV1")?,
            &state,
            Policy::UrUnreserved,
        )?;
        assert_eq!(activation.next_action()?, Some(Action::WriteResv(true)));
        activation.write_result(true)?;
        assert_eq!(activation.next_action()?, Some(Action::ReadRcb));
        let reserved = vector(&format!("urcb_reserved_{edition}_response"));
        let reserved_value = read_value(&reserved)?;
        let reserved_state = layout.read(&reserved_value)?;
        activation.readback(&reserved_state)?;
        assert_eq!(activation.next_action()?, Some(Action::WriteRptEna(true)));
        activation.write_result(true)?;
        assert_eq!(activation.next_action()?, Some(Action::ReadRcb));
        let enabled = vector(&format!("urcb_enabled_{edition}_response"));
        let enabled_value = read_value(&enabled)?;
        let enabled_state = layout.read(&enabled_value)?;
        activation.readback(&enabled_state)?;
        assert_eq!(activation.phase(), Phase::EnabledWithoutBaseline);
        activation.live_readback(&enabled_state)?;
    }
    Ok(())
}

#[test]
fn resume_uses_the_receipt_after_reservation_and_distinguishes_refusals(
) -> Result<(), Box<dyn Error>> {
    let attrs = vector("rcb_attributes_ed2_response");
    let Pdu::Response {
        service: Response::GetVariableAccessAttributes { specification, .. },
        ..
    } = decode(&attrs)?
    else {
        return Err("missing buffered schema".into());
    };
    let layout = Layout::from_type(Kind::Buffered, &specification)?;
    let initial = vector("rcb_lifecycle_initial_ed2_response");
    let raw = read_value(&initial)?;
    let state = layout.read(&raw)?;
    let source = binding(true, "LLN0$RP$brcbEV1")?;
    let make = || Activation::new(Arc::clone(&source), &state, Policy::BrTimed { seconds: 60 });
    let saved = [0x21; 8];
    assert_ne!(state.entry_id, Some(saved.as_slice()));
    assert_eq!(make()?.resume_from([0; 8]), Err(Issue::EntryId));
    for bad_value in [true, false] {
        let mut activation = make()?;
        activation.resume_from(saved)?;
        assert_eq!(activation.next_action()?, Some(Action::WriteResvTms(60)));
        activation.write_result(true)?;
        assert_eq!(activation.next_action()?, Some(Action::WriteEntryId(saved)));
        let failure = if bad_value {
            assert_eq!(activation.entry_unavailable(), Issue::ResumeRejected);
            Issue::ResumeRejected
        } else {
            assert_eq!(activation.write_result(false), Err(Issue::WriteRejected));
            Issue::WriteRejected
        };
        assert_eq!(activation.next_action(), Err(failure));
    }
    let mut started = make()?;
    started.next_action()?;
    assert_eq!(started.resume_from(saved), Err(Issue::UnexpectedTransition));
    Ok(())
}

#[test]
fn rejected_use_policy_and_stale_anchor_never_advance_to_enabled() -> Result<(), Box<dyn Error>> {
    let attributes = vector("rcb_attributes_ed2_response");
    let Pdu::Response {
        service: Response::GetVariableAccessAttributes { specification, .. },
        ..
    } = decode(&attributes)?
    else {
        return Err("expected independent BRCB type".into());
    };
    let layout = Layout::from_type(Kind::Buffered, &specification)?;
    let read = vector("rcb_read_ed2_response");
    let Pdu::Response {
        service: Response::Read { results, .. },
        ..
    } = decode(&read)?
    else {
        return Err("expected independent BRCB value".into());
    };
    let [AccessResult::Success(value)] = results.as_slice() else {
        return Err("BRCB Read did not return a structure".into());
    };
    let mut state = layout.read(value)?;
    let report = binding(true, "LLN0$RP$brcbEV1")?;
    state.enabled = true;
    assert!(matches!(
        Activation::new(Arc::clone(&report), &state, Policy::BrTimed { seconds: 60 }),
        Err(Issue::AlreadyEnabled)
    ));
    state.enabled = false;
    state.reservation_time_seconds = Some(60);
    let mut previously_reserved =
        Activation::new(Arc::clone(&report), &state, Policy::BrTimed { seconds: 60 })?;
    assert_eq!(
        previously_reserved.next_action()?,
        Some(Action::WriteResvTms(60))
    );
    assert_eq!(
        previously_reserved.write_result(false),
        Err(Issue::WriteRejected)
    );
    assert_eq!(previously_reserved.phase(), Phase::Invalid);
    assert!(matches!(
        Activation::new(
            Arc::clone(&report),
            &state,
            Policy::BrPreconfigured { seconds: 60 }
        ),
        Err(Issue::ReservationBusy)
    ));
    state.reservation_time_seconds = Some(-1);
    assert!(matches!(
        Activation::new(Arc::clone(&report), &state, Policy::BrTimed { seconds: 60 }),
        Err(Issue::PolicyMismatch)
    ));
    let mut preconfigured = Activation::new(
        Arc::clone(&report),
        &state,
        Policy::BrPreconfigured { seconds: 60 },
    )?;
    assert_eq!(preconfigured.next_action()?, Some(Action::WriteResvTms(60)));
    assert_eq!(preconfigured.write_result(false), Err(Issue::WriteRejected));
    assert_eq!(preconfigured.phase(), Phase::Invalid);
    assert_eq!(preconfigured.next_action(), Err(Issue::WriteRejected));
    state.reservation_time_seconds = Some(0);
    let mut activation =
        Activation::new(Arc::clone(&report), &state, Policy::BrTimed { seconds: 60 })?;
    assert_eq!(activation.next_action()?, Some(Action::WriteResvTms(60)));
    activation.write_result(true)?;
    assert!(matches!(
        activation.next_action()?,
        Some(Action::WriteEntryId(_))
    ));
    activation.write_result(true)?;
    assert_eq!(activation.next_action()?, Some(Action::ReadRcb));
    state.reservation_time_seconds = Some(60);
    state.entry_id = Some(&[0; 8]);
    assert_eq!(activation.readback(&state), Err(Issue::AnchorReadback));
    assert_eq!(activation.phase(), Phase::Invalid);
    assert_eq!(activation.failure(), Some(Issue::AnchorReadback));
    Ok(())
}

#[test]
fn empty_buffer_and_preconfigured_urcb_still_require_state_readback() -> Result<(), Box<dyn Error>>
{
    let attributes = vector("rcb_attributes_ed21_response");
    let Pdu::Response {
        service: Response::GetVariableAccessAttributes { specification, .. },
        ..
    } = decode(&attributes)?
    else {
        return Err("expected BRCB type".into());
    };
    let layout = Layout::from_type(Kind::Buffered, &specification)?;
    let read = vector("rcb_read_ed21_response");
    let value = read_value(&read)?;
    let mut state = layout.read(&value)?;
    state.entry_id = Some(&[0; 8]);
    let mut empty = Activation::new(
        binding(true, "LLN0$RP$brcbEV1")?,
        &state,
        Policy::BrTimed { seconds: 60 },
    )?;
    assert_eq!(empty.next_action()?, Some(Action::WriteResvTms(60)));
    empty.write_result(true)?;
    assert_eq!(empty.next_action()?, Some(Action::ReadRcb));
    state.reservation_time_seconds = Some(60);
    empty.readback(&state)?;
    assert_eq!(empty.next_action()?, Some(Action::WriteRptEna(true)));
    let attributes = vector("urcb_attributes_ed21_response");
    let Pdu::Response {
        service: Response::GetVariableAccessAttributes { specification, .. },
        ..
    } = decode(&attributes)?
    else {
        return Err("expected URCB type".into());
    };
    let layout = Layout::from_type(Kind::Unbuffered, &specification)?;
    let read = vector("urcb_read_ed21_response");
    let value = read_value(&read)?;
    let mut state = layout.read(&value)?;
    state.reservation = Some(true);
    let report = binding(false, "LLN0$RP$urcbEV1")?;
    assert!(matches!(
        Activation::new(Arc::clone(&report), &state, Policy::UrUnreserved),
        Err(Issue::PolicyMismatch)
    ));
    let mut preconfigured = Activation::new(report, &state, Policy::UrPreconfigured)?;
    assert_eq!(preconfigured.next_action()?, Some(Action::WriteResv(true)));
    preconfigured.write_result(true)?;
    assert_eq!(preconfigured.next_action()?, Some(Action::ReadRcb));
    preconfigured.readback(&state)?;
    assert_eq!(
        preconfigured.next_action()?,
        Some(Action::WriteRptEna(true))
    );
    preconfigured.write_result(true)?;
    assert_eq!(preconfigured.next_action()?, Some(Action::ReadRcb));
    assert_eq!(preconfigured.readback(&state), Err(Issue::StateReadback));
    assert_eq!(preconfigured.phase(), Phase::Invalid);
    assert_eq!(preconfigured.association_lost(), Issue::StateReadback);
    assert_eq!(preconfigured.next_action(), Err(Issue::StateReadback));
    Ok(())
}

#[test]
fn independent_editions_enable_disabled_gi_without_changing_other_triggers(
) -> Result<(), Box<dyn Error>> {
    for edition in ["ed1", "ed2", "ed21"] {
        let attributes = vector(&format!("urcb_attributes_{edition}_response"));
        let Pdu::Response {
            service: Response::GetVariableAccessAttributes { specification, .. },
            ..
        } = decode(&attributes)?
        else {
            return Err("expected URCB type".into());
        };
        let layout = Layout::from_type(Kind::Unbuffered, &specification)?;
        let initial = vector(&format!("urcb_gi_off_initial_{edition}_response"));
        let initial_value = read_value(&initial)?;
        let state = layout.read(&initial_value)?;
        assert!(!state.triggers.general_interrogation);
        let mut activation = Activation::new(
            binding(false, "LLN0$RP$urcbEV1")?,
            &state,
            Policy::UrUnreserved,
        )?;
        assert_eq!(activation.next_action()?, Some(Action::WriteResv(true)));
        activation.write_result(true)?;
        assert_eq!(activation.next_action()?, Some(Action::ReadRcb));
        let reserved = vector(&format!("urcb_gi_off_reserved_{edition}_response"));
        let reserved_value = read_value(&reserved)?;
        let reserved_state = layout.read(&reserved_value)?;
        assert_eq!(reserved_state.reservation, Some(true));
        assert!(!reserved_state.triggers.general_interrogation);
        activation.readback(&reserved_state)?;
        let mut expected = reserved_state.triggers;
        expected.general_interrogation = true;
        assert_eq!(
            activation.next_action()?,
            Some(Action::WriteTrgOps(expected))
        );
        activation.write_result(true)?;
        assert_eq!(activation.next_action()?, Some(Action::ReadRcb));
        let configured = vector(&format!("urcb_gi_on_readback_{edition}_response"));
        let configured_value = read_value(&configured)?;
        let configured_state = layout.read(&configured_value)?;
        assert_eq!(configured_state.triggers, expected);
        activation.readback(&configured_state)?;
        assert_eq!(activation.next_action()?, Some(Action::WriteRptEna(true)));
        activation.write_result(true)?;
        assert_eq!(activation.next_action()?, Some(Action::ReadRcb));
        let enabled = vector(&format!("urcb_gi_on_enabled_{edition}_response"));
        let enabled_value = read_value(&enabled)?;
        let enabled_state = layout.read(&enabled_value)?;
        assert!(enabled_state.enabled);
        activation.readback(&enabled_state)?;
        assert_eq!(activation.phase(), Phase::EnabledWithoutBaseline);
    }
    Ok(())
}

#[test]
fn rejected_or_unapplied_gi_trigger_never_enables_reporting() -> Result<(), Box<dyn Error>> {
    let attributes = vector("urcb_attributes_ed21_response");
    let Pdu::Response {
        service: Response::GetVariableAccessAttributes { specification, .. },
        ..
    } = decode(&attributes)?
    else {
        return Err("expected URCB type".into());
    };
    let layout = Layout::from_type(Kind::Unbuffered, &specification)?;
    let initial = vector("urcb_gi_off_initial_ed21_response");
    let initial_value = read_value(&initial)?;
    let initial_state = layout.read(&initial_value)?;
    let reserved = vector("urcb_gi_off_reserved_ed21_response");
    let reserved_value = read_value(&reserved)?;
    let reserved_state = layout.read(&reserved_value)?;
    let report = binding(false, "LLN0$RP$urcbEV1")?;
    let mut rejected = Activation::new(Arc::clone(&report), &initial_state, Policy::UrUnreserved)?;
    rejected.next_action()?;
    rejected.write_result(true)?;
    rejected.next_action()?;
    rejected.readback(&reserved_state)?;
    assert!(matches!(
        rejected.next_action()?,
        Some(Action::WriteTrgOps(_))
    ));
    assert_eq!(rejected.write_result(false), Err(Issue::WriteRejected));
    assert_eq!(rejected.next_action(), Err(Issue::WriteRejected));
    let mut unapplied = Activation::new(report, &initial_state, Policy::UrUnreserved)?;
    unapplied.next_action()?;
    unapplied.write_result(true)?;
    unapplied.next_action()?;
    unapplied.readback(&reserved_state)?;
    assert!(matches!(
        unapplied.next_action()?,
        Some(Action::WriteTrgOps(_))
    ));
    unapplied.write_result(true)?;
    assert_eq!(unapplied.next_action()?, Some(Action::ReadRcb));
    assert_eq!(
        unapplied.readback(&reserved_state),
        Err(Issue::StateReadback)
    );
    assert_eq!(unapplied.phase(), Phase::Invalid);
    Ok(())
}
