use ng_proto_iec104::{
    asdu::{Cause, Identifier},
    command::{Message, Request},
    interrogation::{Conclusion, Error, Kind, Progress, Transaction},
};
use std::error::Error as StdError;

type TestResult<T = ()> = Result<T, Box<dyn StdError>>;

fn request(type_id: u8, qualifier: u8, ca: u16) -> TestResult<(Request, Identifier, [u8; 4])> {
    let common = ca.to_le_bytes();
    let identifier = Identifier::try_from(&[type_id, 1, 6, 9, common[0], common[1]][..])?;
    let body = [0, 0, 0, qualifier];
    let request = Request::try_from(Message::try_from((identifier, &body[..]))?)?;
    Ok((request, identifier, body))
}

/// Every established group retains its own echo while sharing the service fence.
#[test]
fn general_and_read_counter_groups_wait_for_ordered_termination() -> TestResult {
    for (type_id, qualifiers, kind) in [(100, 20..=36, Kind::General), (101, 1..=5, Kind::Counter)]
    {
        let mut expected_target = None;
        for qualifier in qualifiers {
            let (request, mut identifier, body) = request(type_id, qualifier, 0x1234)?;
            let mut transaction = Transaction::try_from(request)?;
            assert_eq!(transaction.target().kind, kind);
            assert_eq!(transaction.target().common_address, 0x1234);
            assert_eq!(transaction.qualifier(), qualifier);
            if let Some(target) = expected_target {
                assert_eq!(transaction.target(), target);
            }
            expected_target = Some(transaction.target());
            identifier.transmission.cause = Cause::ActivationTerm;
            assert_eq!(transaction.receive(identifier, &body), None);
            identifier.transmission.cause = Cause::ActivationCon;
            assert_eq!(
                transaction.receive(identifier, &body),
                Some(Progress::Accepted)
            );
            assert_eq!(transaction.receive(identifier, &body), None);
            identifier.transmission.cause = Cause::ActivationTerm;
            assert_eq!(
                transaction.receive(identifier, &body),
                Some(Progress::Finished(Conclusion::Completed))
            );
            assert_eq!(transaction.receive(identifier, &body), None);
        }
    }
    Ok(())
}

/// A matching monitoring value or modified native echo cannot complete a query.
#[test]
fn mismatched_header_payload_and_unrelated_data_leave_the_request_pending() -> TestResult {
    for (type_id, qualifier) in [(100, 20), (101, 5)] {
        let (request, mut identifier, body) = request(type_id, qualifier, 0x1234)?;
        let mut transaction = Transaction::try_from(request)?;
        identifier.transmission.cause = Cause::ActivationCon;
        for offset in 0..6 {
            let mut altered = <[u8; 6]>::from(identifier);
            altered[offset] = if offset == 2 {
                3
            } else {
                altered[offset] ^ 0x80
            };
            if let Ok(other) = Identifier::try_from(altered.as_slice()) {
                assert_eq!(transaction.receive(other, &body), None);
            }
        }
        for offset in 0..body.len() {
            let mut altered = body;
            altered[offset] ^= 1;
            assert_eq!(transaction.receive(identifier, &altered), None);
        }
        let telemetry = Identifier::try_from(&[1, 1, 20, 9, 0x34, 0x12][..])?;
        assert_eq!(transaction.receive(telemetry, &[7, 0, 1, 1]), None);
        assert_eq!(
            transaction.receive(identifier, &body),
            Some(Progress::Accepted)
        );
        identifier.transmission.cause = Cause::ActivationTerm;
        assert_eq!(
            transaction.receive(identifier, &body),
            Some(Progress::Finished(Conclusion::Completed))
        );
    }
    Ok(())
}

/// Explicit peer rejection remains definitive before/after acceptance.
#[test]
fn negative_confirmations_and_standard_errors_are_terminal() -> TestResult {
    for (type_id, qualifier) in [(100, 20), (101, 5)] {
        for cause in [
            Cause::ActivationCon,
            Cause::ActivationTerm,
            Cause::UnknownTypeId,
            Cause::UnknownCOT,
            Cause::UnknownCA,
            Cause::UnknownIOA,
        ] {
            let (request, mut identifier, body) = request(type_id, qualifier, 1)?;
            let mut transaction = Transaction::try_from(request)?;
            if cause == Cause::ActivationTerm {
                identifier.transmission.cause = Cause::ActivationCon;
                assert_eq!(
                    transaction.receive(identifier, &body),
                    Some(Progress::Accepted)
                );
            }
            identifier.transmission.cause = cause;
            identifier.transmission.negative = true;
            assert_eq!(
                transaction.receive(identifier, &body),
                Some(Progress::Finished(Conclusion::Rejected(cause)))
            );
            identifier.transmission.cause = Cause::ActivationCon;
            identifier.transmission.negative = false;
            assert_eq!(transaction.receive(identifier, &body), None);
        }
    }
    Ok(())
}

/// The read service denies every established freeze/reset encoding independently
/// of driver configuration, and does not inherit another service or broadcast.
#[test]
fn native_admission_rejects_side_effects_broadcasts_and_other_services() -> TestResult {
    for raw in 0..=u8::MAX {
        let prepared = request(101, raw, 1);
        if (1..=5).contains(&(raw % 64)) {
            let (request, _, _) = prepared?;
            if raw < 64 {
                assert_eq!(Transaction::try_from(request)?.qualifier(), raw);
            } else {
                assert!(matches!(
                    Transaction::try_from(request),
                    Err(Error::CounterSideEffect)
                ));
            }
        } else {
            assert!(prepared.is_err());
        }
    }
    for (type_id, qualifier) in [(100, 20), (101, 5)] {
        for ca in [0, u16::MAX] {
            let (request, _, _) = request(type_id, qualifier, ca)?;
            assert!(matches!(
                Transaction::try_from(request),
                Err(Error::CommonAddress)
            ));
        }
    }
    let (_, mut identifier, body) = request(100, 20, 1)?;
    identifier.transmission.cause = Cause::Deactivation;
    let deactivate = Request::try_from(Message::try_from((identifier, &body[..]))?)?;
    assert!(matches!(
        Transaction::try_from(deactivate),
        Err(Error::Request)
    ));
    let identifier = Identifier::try_from(&[45, 1, 6, 0, 1, 0][..])?;
    let control = Request::try_from(Message::try_from((identifier, &[7, 0, 1, 1][..]))?)?;
    assert!(matches!(
        Transaction::try_from(control),
        Err(Error::Request)
    ));
    Ok(())
}
