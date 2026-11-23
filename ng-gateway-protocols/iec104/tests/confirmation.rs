use ng_proto_iec104::{
    asdu::{Cause, Identifier},
    command::{Message, Request},
    confirmation::{Confirmation, Operation, Transaction},
};

/// All process-control layouts retain exact qualifiers, values and CP56 timestamps.
#[test]
fn every_execute_layout_matches_full_native_facts_and_distinguishes_select_and_deactivation(
) -> Result<(), Box<dyn std::error::Error>> {
    for (untimed, value) in [
        (45, vec![1]),
        (46, vec![2]),
        (47, vec![2]),
        (48, vec![0, 0x40, 0]),
        (49, vec![0xff, 0x7f, 0]),
        (50, vec![0, 0, 0, 0x80, 0]),
        (51, vec![0x78, 0x56, 0x34, 0x12]),
    ] {
        for timed in [false, true] {
            let type_id = if timed { untimed + 13 } else { untimed };
            let mut wire = vec![type_id, 1, 6, 9, 0x34, 0x12, 0xff, 0xff, 0xff];
            wire.extend_from_slice(&value);
            if timed {
                wire.extend_from_slice(&[0xd2, 4, 18, 3, 5, 6, 26]);
            }
            let mut identifier = Identifier::try_from(&wire[..6])?;
            let request = Request::try_from(Message::try_from((identifier, &wire[6..]))?)?;
            let mut transaction = Transaction::try_from(request)?;
            identifier.transmission.cause = Cause::ActivationCon;
            if timed {
                let mut altered = wire[6..].to_vec();
                *altered.last_mut().ok_or("CP56 absent")? ^= 1;
                assert_eq!(transaction.receive(identifier, &altered), None);
            }
            assert_eq!(
                transaction.receive(identifier, &wire[6..]),
                Some(Confirmation::Accepted)
            );
            identifier.transmission.cause = Cause::ActivationTerm;
            assert_eq!(
                transaction.receive(identifier, &wire[6..]),
                Some(Confirmation::Terminated)
            );
            identifier.transmission.cause = Cause::Deactivation;
            assert!(Transaction::try_from(Request::try_from(Message::try_from((
                identifier,
                &wire[6..]
            ))?)?)
            .is_err());
            if untimed != 51 {
                identifier.transmission.cause = Cause::Activation;
                let qualifier = 6 + 3 + value.len() - 1;
                wire[qualifier] |= 0x80;
                let request = Request::try_from(Message::try_from((identifier, &wire[6..]))?)?;
                assert_eq!(Operation::try_from(request)?, Operation::Select);
                Transaction::try_from(request)?;
            }
        }
    }
    Ok(())
}

/// Literal vectors keep COT, OA, full IOA and SCO independent of constructors.
fn transaction() -> Result<(Transaction, Identifier, Vec<u8>), Box<dyn std::error::Error>> {
    let request = [45, 1, 6, 9, 0x34, 0x12, 7, 0, 1, 1];
    let identifier = Identifier::try_from(&request[..6])?;
    let transaction = Transaction::try_from(Request::try_from(Message::try_from((
        identifier,
        &request[6..],
    ))?)?)?;
    Ok((transaction, identifier, request[6..].to_vec()))
}

/// ACT_CON is acceptance; execution requires the subsequent matching ACT_TERM.
#[test]
fn acceptance_and_completion_require_the_original_identity_and_order(
) -> Result<(), Box<dyn std::error::Error>> {
    let (mut tx, mut identifier, body) = transaction()?;
    assert_eq!(u32::from(tx.target().address), 0x010007);
    identifier.transmission.cause = Cause::ActivationTerm;
    assert_eq!(tx.receive(identifier, &body), None);
    identifier.transmission.cause = Cause::ActivationCon;
    for byte in [0usize, 1, 2, 3, 4, 5] {
        let mut raw = <[u8; 6]>::from(identifier);
        // Changing COT to an unrelated established cause is also unrelated.
        raw[byte] = if byte == 2 { 3 } else { raw[byte] ^ 0x80 };
        if let Ok(other) = Identifier::try_from(raw.as_slice()) {
            assert_eq!(tx.receive(other, &body), None, "identifier byte {byte}");
        }
    }
    for byte in 0..body.len() {
        let mut other = body.clone();
        other[byte] ^= 1;
        assert_eq!(tx.receive(identifier, &other), None, "payload byte {byte}");
    }
    assert_eq!(tx.receive(identifier, &body), Some(Confirmation::Accepted));
    assert_eq!(tx.receive(identifier, &body), None);
    identifier.transmission.cause = Cause::ActivationTerm;
    assert_eq!(
        tx.receive(identifier, &body),
        Some(Confirmation::Terminated)
    );
    assert_eq!(tx.receive(identifier, &body), None);
    Ok(())
}

/// Standardized errors and negative confirmations never become positive acceptance.
#[test]
fn correlated_rejection_is_terminal_and_cannot_be_overwritten(
) -> Result<(), Box<dyn std::error::Error>> {
    for cause in [
        Cause::ActivationCon,
        Cause::UnknownTypeId,
        Cause::UnknownCOT,
        Cause::UnknownCA,
        Cause::UnknownIOA,
    ] {
        let (mut tx, mut identifier, body) = transaction()?;
        identifier.transmission.cause = cause;
        identifier.transmission.negative = cause == Cause::ActivationCon;
        assert_eq!(
            tx.receive(identifier, &body),
            Some(Confirmation::Rejected(cause))
        );
        identifier.transmission.cause = Cause::ActivationTerm;
        identifier.transmission.negative = false;
        assert_eq!(tx.receive(identifier, &body), None);
    }
    Ok(())
}

/// Literal SE/COT vectors separate selection and release from process execution.
#[test]
fn select_and_cancel_confirm_exact_native_facts_without_execute_completion(
) -> Result<(), Box<dyn std::error::Error>> {
    for (type_id, value) in [
        (45, vec![0x81]),
        (46, vec![0x82]),
        (47, vec![0x82]),
        (48, vec![0, 0x40, 0x80]),
        (49, vec![0xff, 0x7f, 0x80]),
        (50, vec![0, 0, 0, 0x80, 0x80]),
    ] {
        for timed in [false, true] {
            let mut wire = vec![
                type_id + if timed { 13 } else { 0 },
                1,
                6,
                9,
                0x34,
                0x12,
                7,
                0,
                1,
            ];
            wire.extend_from_slice(&value);
            if timed {
                wire.extend_from_slice(&[0xd2, 4, 18, 3, 5, 6, 26]);
            }
            for (request_cot, response_cot, operation, result) in [
                (
                    6,
                    Cause::ActivationCon,
                    Operation::Select,
                    Confirmation::Selected,
                ),
                (
                    8,
                    Cause::DeactivationCon,
                    Operation::Cancel,
                    Confirmation::Cancelled,
                ),
            ] {
                wire[2] = request_cot;
                let mut identifier = Identifier::try_from(&wire[..6])?;
                let request = Request::try_from(Message::try_from((identifier, &wire[6..]))?)?;
                assert_eq!(Operation::try_from(request)?, operation);
                let mut transaction = Transaction::try_from(request)?;
                for unrelated in [
                    Cause::ActivationTerm,
                    Cause::Spontaneous,
                    if request_cot == 6 {
                        Cause::DeactivationCon
                    } else {
                        Cause::ActivationCon
                    },
                ] {
                    identifier.transmission.cause = unrelated;
                    assert_eq!(transaction.receive(identifier, &wire[6..]), None);
                }
                identifier.transmission.cause = response_cot;
                for byte in [0usize, 1, 2, 3, 4, 5] {
                    let mut other = <[u8; 6]>::from(identifier);
                    other[byte] ^= if byte == 2 { 0x80 } else { 1 };
                    if let Ok(other) = Identifier::try_from(other.as_slice()) {
                        assert_eq!(transaction.receive(other, &wire[6..]), None);
                    }
                }
                for byte in 6..wire.len() {
                    let mut other = wire[6..].to_vec();
                    other[byte - 6] ^= 1;
                    assert_eq!(transaction.receive(identifier, &other), None);
                }
                assert_eq!(transaction.receive(identifier, &wire[6..]), Some(result));
                assert_eq!(transaction.receive(identifier, &wire[6..]), None);
                identifier.transmission.cause = Cause::ActivationTerm;
                assert_eq!(transaction.receive(identifier, &wire[6..]), None);
                for cause in [
                    response_cot,
                    Cause::UnknownTypeId,
                    Cause::UnknownCOT,
                    Cause::UnknownCA,
                    Cause::UnknownIOA,
                ] {
                    let mut rejected = Transaction::try_from(request)?;
                    identifier.transmission.cause = cause;
                    identifier.transmission.negative = cause == response_cot;
                    assert_eq!(
                        rejected.receive(identifier, &wire[6..]),
                        Some(Confirmation::Rejected(cause))
                    );
                    identifier.transmission.negative = false;
                    identifier.transmission.cause = response_cot;
                    assert_eq!(rejected.receive(identifier, &wire[6..]), None);
                }
            }
        }
    }
    Ok(())
}

/// Bitstring objects have no SE qualifier; neither selection nor cancellation is invented.
#[test]
fn bitstring_deactivation_and_system_services_have_no_selection_transaction(
) -> Result<(), Box<dyn std::error::Error>> {
    for wire in [
        vec![51, 1, 8, 0, 1, 0, 7, 0, 0, 1, 2, 3, 4],
        vec![100, 1, 6, 0, 1, 0, 0, 0, 0, 20],
    ] {
        let identifier = Identifier::try_from(&wire[..6])?;
        let request = Request::try_from(Message::try_from((identifier, &wire[6..]))?)?;
        assert!(Transaction::try_from(request).is_err());
    }
    Ok(())
}

/// Phase conversion changes only COT and SE, retaining every admitted wire fact.
#[test]
fn phase_conversion_keeps_output_mode_value_and_original_timestamp(
) -> Result<(), Box<dyn std::error::Error>> {
    for (kind, value) in [
        (45, vec![5]),
        (46, vec![14]),
        (47, vec![10]),
        (48, vec![0, 0x40, 0]),
        (49, vec![0xff, 0x7f, 0]),
        (50, vec![0, 0, 0, 0x80, 0]),
    ] {
        for timed in [false, true] {
            let mut wire = vec![
                kind + if timed { 13 } else { 0 },
                1,
                6,
                9,
                0x34,
                0x12,
                7,
                0,
                1,
            ];
            wire.extend_from_slice(&value);
            let qualifier = wire.len() - 1;
            if timed {
                wire.extend_from_slice(&[0xd2, 4, 18, 3, 5, 6, 26]);
            }
            let request = Request::try_from(Message::try_from((
                Identifier::try_from(&wire[..6])?,
                &wire[6..],
            ))?)?;
            let selected = Request::try_from((request, Operation::Select))?;
            for phase in [Operation::Select, Operation::Execute, Operation::Cancel] {
                let derived = Request::try_from((selected, phase))?;
                assert_eq!(Operation::try_from(derived)?, phase);
                let mut expected = wire.clone();
                expected[2] = if phase == Operation::Cancel { 8 } else { 6 };
                expected[qualifier] |= if phase == Operation::Execute { 0 } else { 0x80 };
                let mut actual = [0; 255];
                let used = Message::from(derived).write(&mut actual)?;
                assert_eq!(&actual[..used], expected.as_slice());
            }
        }
    }
    let wire = [51, 1, 6, 9, 1, 0, 7, 0, 0, 1, 2, 3, 4];
    let request = Request::try_from(Message::try_from((
        Identifier::try_from(&wire[..6])?,
        &wire[6..],
    ))?)?;
    assert!(Request::try_from((request, Operation::Select)).is_err());
    assert!(Request::try_from((request, Operation::Cancel)).is_err());
    Ok(())
}
