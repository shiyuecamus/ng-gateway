//! Original serial, send fact, response qualification and caller-deadline ownership.

use bytes::Bytes;
use ng_proto_mc::{
    command::{Access, Batch},
    device::Addressing,
    error::Error,
    frame::{Format, Route},
    planner::WriteFrame,
    transaction::{Association, Prepared},
};
use std::{
    error::Error as StdError,
    time::{Duration, Instant},
};

type TestResult = Result<(), Box<dyn StdError>>;
fn prepared(format: Format) -> Result<Prepared, Box<dyn StdError>> {
    let frame = WriteFrame::Batch {
        batch: Batch {
            address: "D100".parse()?,
            addressing: if format == Format::OneE {
                Addressing::Legacy
            } else {
                Addressing::Standard
            },
            access: Access::Words,
            points: 1,
        },
        data: Bytes::from_static(&[1, 0]),
    };
    Ok(Prepared::write(
        &frame,
        format,
        Route {
            network: 0,
            pc: 0xff,
            module_io: 0x03ff,
            station: 0,
        },
        16,
        1920,
        4096,
    )?)
}
fn ack(format: Format, serial: u16) -> Vec<u8> {
    match format {
        Format::OneE => vec![0x83, 0],
        Format::ThreeE => vec![0xd0, 0, 0, 0xff, 0xff, 3, 0, 2, 0, 0, 0],
        Format::FourE => vec![
            0xd4,
            0,
            serial as u8,
            (serial >> 8) as u8,
            0,
            0,
            0,
            0xff,
            0xff,
            3,
            0,
            2,
            0,
            0,
            0,
        ],
    }
}

#[test]
fn four_e_original_serials_are_unique_until_a_drained_association_is_retired() -> TestResult {
    let mut owner = Association::new(Format::FourE, 4096)?;
    let now = Instant::now();
    let template = prepared(Format::FourE)?;
    for serial in 0..=u16::MAX {
        let bound = owner.begin(template.clone(), now + Duration::from_secs(10), now)?;
        assert_eq!(bound.expected.serial, Some(serial));
        assert_eq!(&bound.bytes[2..4], &serial.to_le_bytes());
        owner.sent(now)?;
        assert_eq!(
            owner
                .complete(&ack(Format::FourE, serial), now)?
                .status
                .code,
            0
        );
    }
    assert!(owner.exhausted());
    assert!(matches!(
        owner.begin(template, now + Duration::from_secs(10), now),
        Err(Error::Capacity {
            resource: "nonreusable association serials",
            ..
        })
    ));
    Ok(())
}

#[test]
fn actual_complete_send_is_required_before_a_response_can_accept_a_control() -> TestResult {
    for format in [Format::OneE, Format::ThreeE, Format::FourE] {
        let mut owner = Association::new(format, 4096)?;
        let now = Instant::now();
        owner.begin(prepared(format)?, now + Duration::from_secs(1), now)?;
        assert!(owner.complete(&ack(format, 0), now).is_err());
        assert!(owner
            .begin(prepared(format)?, now + Duration::from_secs(1), now)
            .is_err());
    }
    Ok(())
}

#[test]
fn original_deadline_expires_without_input_and_cannot_be_renewed() -> TestResult {
    let now = Instant::now();
    let mut owner = Association::new(Format::ThreeE, 4096)?;
    assert!(matches!(
        owner.begin(prepared(Format::ThreeE)?, now, now),
        Err(Error::Deadline { .. })
    ));
    owner.begin(
        prepared(Format::ThreeE)?,
        now + Duration::from_millis(10),
        now,
    )?;
    assert!(matches!(
        owner.sent(now + Duration::from_millis(10)),
        Err(Error::Deadline { .. })
    ));
    assert!(owner
        .begin(prepared(Format::ThreeE)?, now + Duration::from_secs(1), now)
        .is_err());
    Ok(())
}

#[test]
fn malformed_original_qualification_poison_is_never_reused_by_the_next_request() -> TestResult {
    let now = Instant::now();
    let mut owner = Association::new(Format::FourE, 4096)?;
    owner.begin(prepared(Format::FourE)?, now + Duration::from_secs(1), now)?;
    owner.sent(now)?;
    assert!(matches!(
        owner.complete(&ack(Format::FourE, 1), now),
        Err(Error::Field {
            field: "4E response serial",
            ..
        })
    ));
    assert!(owner
        .begin(prepared(Format::FourE)?, now + Duration::from_secs(1), now)
        .is_err());
    Ok(())
}
