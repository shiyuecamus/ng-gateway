//! Original Mitsubishi manual vectors; no production response builder roundtrip.

use ng_proto_mc::{
    error::Error,
    frame::{request, Boundary, Expectation, Format, Response, Route},
};
use std::error::Error as StdError;

type TestResult = Result<(), Box<dyn StdError>>;

fn route() -> Route {
    Route {
        network: 0,
        pc: 0xff,
        module_io: 0x03ff,
        station: 0,
    }
}

#[test]
fn original_1e_m100_twelve_bits_vector_and_request_owned_stream_boundary() -> TestResult {
    let expected = Expectation {
        format: Format::OneE,
        route: route(),
        serial: None,
        legacy_command: Some(0),
        payload_bytes: 6,
    };
    let raw = request(expected, 10, &[0x64, 0, 0, 0, 0x20, 0x4d, 12, 0], 64)?;
    assert_eq!(
        &raw[..],
        &[0, 0xff, 10, 0, 0x64, 0, 0, 0, 0x20, 0x4d, 12, 0]
    );
    let response = &[0x80, 0, 0x10, 0x10, 0x10, 0x10, 0x10, 0x10];
    for cut in 0..response.len() {
        assert!(matches!(
            Boundary::inspect(&response[..cut], expected, 8)?,
            Boundary::More { .. }
        ));
    }
    let view = Response::decode(response, expected, 8)?;
    assert_eq!(view.payload, &[0x10; 6]);
    assert_eq!(view.status.code, 0);
    let joined = [response.as_slice(), &[0x81, 0]].concat();
    assert_eq!(
        Boundary::inspect(&joined, expected, 64)?,
        Boundary::Complete { bytes: 8 }
    );
    assert!(Response::decode(&joined, expected, 64).is_err());
    assert!(matches!(
        Boundary::inspect(&[0x81, 0], expected, 64),
        Err(Error::Field {
            field: "1E response command",
            ..
        })
    ));
    Ok(())
}

#[test]
fn legacy_5b_preserves_the_extra_abnormal_code_without_waiting_for_success_data() -> TestResult {
    let expected = Expectation {
        format: Format::OneE,
        route: route(),
        serial: None,
        legacy_command: Some(1),
        payload_bytes: 512,
    };
    assert_eq!(
        Boundary::inspect(&[0x81, 0x5b], expected, 1024)?,
        Boundary::More { needed: 3 }
    );
    let error = Response::decode(&[0x81, 0x5b, 0x10], expected, 1024)?;
    assert_eq!(error.status.code, 0x5b);
    assert_eq!(error.status.abnormal, Some(0x10));
    assert!(error.payload.is_empty());
    let plain = Response::decode(&[0x81, 0x10], expected, 1024)?;
    assert_eq!(plain.status.code, 0x10);
    assert_eq!(plain.status.abnormal, None);
    Ok(())
}

#[test]
fn modern_families_have_distinct_original_headers_and_serial_qualification() -> TestResult {
    let body = &[1, 4, 0, 0, 100, 0, 0, 0x90, 12, 0];
    let three = Expectation {
        format: Format::ThreeE,
        route: route(),
        serial: None,
        legacy_command: None,
        payload_bytes: 2,
    };
    let encoded = request(three, 10, body, 64)?;
    assert_eq!(
        &encoded[..11],
        &[0x50, 0, 0, 0xff, 0xff, 3, 0, 12, 0, 10, 0]
    );
    let four = Expectation {
        format: Format::FourE,
        serial: Some(0x1234),
        ..three
    };
    let encoded = request(four, 10, body, 64)?;
    assert_eq!(
        &encoded[..15],
        &[0x54, 0, 0x34, 0x12, 0, 0, 0, 0xff, 0xff, 3, 0, 12, 0, 10, 0]
    );
    let reply = [
        0xd4, 0, 0x34, 0x12, 0, 0, 0, 0xff, 0xff, 3, 0, 4, 0, 0, 0, 0x34, 0x12,
    ];
    assert_eq!(Response::decode(&reply, four, 64)?.payload, &[0x34, 0x12]);
    for index in [2, 4, 6, 7, 8, 10] {
        let mut wrong = reply;
        wrong[index] ^= 1;
        assert!(
            Response::decode(&wrong, four, 64).is_err(),
            "corrupt field {index}"
        );
    }
    let mut wrong = reply;
    wrong[11] = 1;
    assert!(matches!(
        Response::decode(&wrong, four, 64),
        Err(Error::Field {
            field: "response data length",
            ..
        })
    ));
    Ok(())
}

#[test]
fn declared_success_and_resource_limits_cannot_be_substituted_by_short_frames() -> TestResult {
    let expected = Expectation {
        format: Format::ThreeE,
        route: route(),
        serial: None,
        legacy_command: None,
        payload_bytes: 2,
    };
    let short_success = [0xd0, 0, 0, 0xff, 0xff, 3, 0, 2, 0, 0, 0];
    assert!(matches!(
        Response::decode(&short_success, expected, 64),
        Err(Error::Field {
            field: "successful response footprint",
            ..
        })
    ));
    assert!(expected.validate(12).is_err());
    assert!(Expectation {
        serial: Some(1),
        ..expected
    }
    .validate(64)
    .is_err());
    assert!(Expectation {
        format: Format::OneE,
        legacy_command: Some(0x7f),
        ..expected
    }
    .validate(64)
    .is_err());
    Ok(())
}
