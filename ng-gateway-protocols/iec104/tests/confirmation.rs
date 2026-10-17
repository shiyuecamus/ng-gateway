use ng_proto_iec104::{
    asdu::{Cause, Identifier},
    command::{Message, Request},
    confirmation::{Confirmation, Transaction},
};

/// All process-control layouts retain exact qualifiers, values and CP56 timestamps.
#[test]
fn every_execute_layout_matches_full_native_facts_and_rejects_select_or_deactivation(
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
                assert!(Transaction::try_from(Request::try_from(Message::try_from((
                    identifier,
                    &wire[6..]
                ))?)?)
                .is_err());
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
