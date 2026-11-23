//! Original positional coverage and complete native-layout planning/projection.

use bytes::Bytes;
use ng_proto_mc::{
    device::Addressing,
    frame::{Format, Status},
    planner::{
        Limits, ReadFrame, ReadPlan, ReadReply, ReadSpec, ReadStatus, WriteFrame, WritePlan,
        WriteSpec,
    },
};
use std::error::Error;

type TestResult = Result<(), Box<dyn Error>>;
fn limits() -> Limits {
    Limits {
        format: Format::ThreeE,
        addressing: Addressing::Extended,
        frame_bytes: 4096,
        batch_words: 960,
        batch_bits: 7168,
        random_read_items: 96,
        random_write_weight: 960,
        random_bit_items: 94,
        items: 4096,
        retained_bytes: 8 * 1024 * 1024,
        frames: 4096,
    }
}

#[test]
fn atomic_write_plan_keeps_full_words_bit_nibbles_and_native_dword_service() -> TestResult {
    let values = [
        WriteSpec {
            address: "D1".parse()?,
            value: Bytes::from_static(&[3, 4]),
        },
        WriteSpec {
            address: "D0".parse()?,
            value: Bytes::from_static(&[1, 2]),
        },
        WriteSpec {
            address: "M0".parse()?,
            value: Bytes::from_static(&[1]),
        },
        WriteSpec {
            address: "M1".parse()?,
            value: Bytes::from_static(&[0]),
        },
        WriteSpec {
            address: "LTN0".parse()?,
            value: Bytes::from_static(&[5, 6, 7, 8]),
        },
    ];
    let plan = WritePlan::new(limits(), &values)?;
    assert!(plan
        .frames()
        .iter()
        .any(|frame| matches!(frame, WriteFrame::Random(_))));
    assert!(plan.frames().iter().any(|frame|matches!(frame,WriteFrame::Batch{batch,data}if batch.address.device.to_string()=="D"&&batch.points==2&&data.as_ref()==[1,2,3,4])));
    assert!(plan.frames().iter().any(|frame|matches!(frame,WriteFrame::Batch{batch,data}if batch.address.device.to_string()=="M"&&batch.points==2&&data.as_ref()==[0x10])));
    let invalid = WriteSpec {
        address: "D0".parse()?,
        value: Bytes::from_static(&[1]),
    };
    assert!(WritePlan::new(limits(), &[invalid]).is_err());
    let invalid = WriteSpec {
        address: "M0".parse()?,
        value: Bytes::from_static(&[2]),
    };
    assert!(WritePlan::new(limits(), &[invalid]).is_err());
    let invalid = WriteSpec {
        address: "D0.1".parse()?,
        value: Bytes::from_static(&[1, 0]),
    };
    assert!(WritePlan::new(limits(), &[invalid]).is_err());
    let mut cap = limits();
    cap.frame_bytes = 32;
    let invalid = WriteSpec {
        address: "D0".parse()?,
        value: Bytes::from(vec![0; 32]),
    };
    assert!(WritePlan::new(cap, &[invalid]).is_err());
    Ok(())
}
fn spec(address: &str, bytes: u16) -> Result<ReadSpec, Box<dyn Error>> {
    Ok(ReadSpec {
        address: address.parse()?,
        value_bytes: bytes,
    })
}

#[test]
fn contiguous_words_coalesce_and_project_in_original_request_order() -> TestResult {
    let plan = ReadPlan::new(limits(), &[spec("D1", 2)?, spec("D0", 2)?])?;
    assert_eq!(plan.frames().len(), 1);
    let values = plan.project(&[ReadReply::Data(Bytes::from_static(&[1, 2, 3, 4]))]);
    assert_eq!(values[0].value.as_deref(), Some(&[3, 4][..]));
    assert_eq!(values[1].value.as_deref(), Some(&[1, 2][..]));
    for replies in [
        vec![],
        vec![ReadReply::Unavailable],
        vec![ReadReply::Data(Bytes::new())],
    ] {
        let values = plan.project(&replies);
        assert_eq!(values.len(), 2);
        assert!(values
            .iter()
            .all(|value| value.status != ReadStatus::Success && value.value.is_none()));
    }
    let status = Status {
        code: 0x5b,
        abnormal: Some(0x10),
    };
    let values = plan.project(&[ReadReply::Rejected(status)]);
    assert_eq!(values[0].status, ReadStatus::Rejected(status));
    Ok(())
}

#[test]
fn native_bit_merging_preserves_nibble_coordinates_and_actual_retention_budget() -> TestResult {
    let mut bounds = limits();
    bounds.retained_bytes = 1;
    let plan = ReadPlan::new(bounds, &[spec("M1", 1)?, spec("M0", 1)?])?;
    assert_eq!(plan.frames().len(), 1);
    let values = plan.project(&[ReadReply::Data(Bytes::from_static(&[0x10]))]);
    assert_eq!(values[0].value.as_deref(), Some(&[0][..]));
    assert_eq!(values[1].value.as_deref(), Some(&[1][..]));
    assert!(plan
        .project(&[ReadReply::Data(Bytes::from_static(&[0x20]))])
        .iter()
        .all(|value| value.status == ReadStatus::Invalid));
    Ok(())
}

#[test]
fn long_timer_value_contact_coil_and_lcn_use_their_original_native_records() -> TestResult {
    let plan = ReadPlan::new(
        limits(),
        &[
            spec("LTN0", 4)?,
            spec("LTC0", 1)?,
            spec("LTS0", 1)?,
            spec("LCN0", 4)?,
        ],
    )?;
    let replies: Vec<_> = plan
        .frames()
        .iter()
        .map(|frame| match frame {
            ReadFrame::Batch(batch) if batch.address.device.to_string() == "LCN" => {
                ReadReply::Data(Bytes::from_static(&[9, 8, 7, 6]))
            }
            _ => ReadReply::Data(Bytes::from_static(&[1, 2, 3, 4, 3, 0xfc, 0xef, 0xbe])),
        })
        .collect();
    let values = plan.project(&replies);
    assert_eq!(values[0].value.as_deref(), Some(&[1, 2, 3, 4][..]));
    assert_eq!(values[1].value.as_deref(), Some(&[1][..]));
    assert_eq!(values[2].value.as_deref(), Some(&[1][..]));
    assert_eq!(values[3].value.as_deref(), Some(&[9, 8, 7, 6][..]));
    let plan = ReadPlan::new(limits(), &[spec("LTN1", 4)?, spec("LTN0", 4)?])?;
    assert_eq!(plan.frames().len(), 1);
    let values = plan.project(&[ReadReply::Data(Bytes::from_static(&[
        1, 2, 3, 4, 0, 0, 0, 0, 5, 6, 7, 8, 3, 0, 0, 0,
    ]))]);
    assert_eq!(values[0].value.as_deref(), Some(&[5, 6, 7, 8][..]));
    Ok(())
}

#[test]
fn bit_of_word_and_long_index_have_explicit_native_projection_and_services() -> TestResult {
    let plan = ReadPlan::new(limits(), &[spec("D0.15", 1)?, spec("LZ0", 4)?])?;
    assert!(plan
        .frames()
        .iter()
        .any(|frame| matches!(frame, ReadFrame::Random(_))));
    let replies: Vec<_> = plan
        .frames()
        .iter()
        .map(|frame| match frame {
            ReadFrame::Random(_) => ReadReply::Data(Bytes::from_static(&[1, 2, 3, 4])),
            _ => ReadReply::Data(Bytes::from_static(&[0, 0x80])),
        })
        .collect();
    let values = plan.project(&replies);
    assert_eq!(values[0].value.as_deref(), Some(&[1][..]));
    assert_eq!(values[1].value.as_deref(), Some(&[1, 2, 3, 4][..]));
    let mut bounds = limits();
    bounds.frames = 1;
    assert!(ReadPlan::new(bounds, &[spec("D0", 2)?, spec("D10", 2)?]).is_err());
    Ok(())
}

#[test]
fn coupled_long_timer_fields_and_overlapping_words_share_one_original_observation() -> TestResult {
    let specs = [spec("LTS0", 1)?, spec("LTN0", 4)?, spec("LTC0", 1)?];
    let plan = ReadPlan::new(limits(), &specs)?;
    assert_eq!(plan.frames().len(), 1);
    let result = plan.project(&[ReadReply::Data(Bytes::from_static(&[
        1, 2, 3, 4, 3, 0xa5, 0xaa, 0xbb,
    ]))]);
    assert_eq!(result[0].value.as_deref(), Some([1].as_slice()));
    assert_eq!(result[1].value.as_deref(), Some([1, 2, 3, 4].as_slice()));
    assert_eq!(result[2].value.as_deref(), Some([1].as_slice()));
    let specs = [spec("D100.7", 1)?, spec("D100", 4)?];
    let plan = ReadPlan::new(limits(), &specs)?;
    assert_eq!(plan.frames().len(), 1);
    let result = plan.project(&[ReadReply::Data(Bytes::from_static(&[
        0x80, 0x12, 0x34, 0x56,
    ]))]);
    assert_eq!(result[0].value.as_deref(), Some([1].as_slice()));
    assert_eq!(
        result[1].value.as_deref(),
        Some([0x80, 0x12, 0x34, 0x56].as_slice())
    );
    Ok(())
}

#[test]
fn random_device_plans_obey_target_counts_weighted_points_and_original_positions() -> TestResult {
    let specs = (0..100)
        .rev()
        .map(|index| spec(&format!("LZ{index}"), 4))
        .collect::<Result<Vec<_>, _>>()?;
    let plan = ReadPlan::new(limits(), &specs)?;
    assert_eq!(plan.frames().len(), 2);
    let replies = plan
        .frames()
        .iter()
        .map(|frame| {
            let ReadFrame::Random(read) = frame else {
                panic!("LZ requires random DWORD service");
            };
            ReadReply::Data(Bytes::from(
                read.double_words
                    .iter()
                    .flat_map(|address| address.head.to_le_bytes())
                    .collect::<Vec<_>>(),
            ))
        })
        .collect::<Vec<_>>();
    for (result, spec) in plan.project(&replies).iter().zip(&specs) {
        assert_eq!(result.status, ReadStatus::Success);
        assert_eq!(
            result.value.as_deref(),
            Some(spec.address.head.to_le_bytes().as_slice())
        );
    }
    let specs = (0..100)
        .map(|index| {
            Ok(WriteSpec {
                address: format!("LTN{index}").parse()?,
                value: Bytes::from_static(&[1, 2, 3, 4]),
            })
        })
        .collect::<Result<Vec<_>, ng_proto_mc::error::Error>>()?;
    let plan = WritePlan::new(limits(), &specs)?;
    assert_eq!(plan.frames().len(), 2);
    for frame in plan.frames() {
        let WriteFrame::Random(write) = frame else {
            panic!("LTN requires random DWORD write");
        };
        assert!(write.double_words.len() * 14 <= limits().random_write_weight);
    }
    let specs = (0..100)
        .map(|index| {
            Ok(WriteSpec {
                address: format!("LTC{index}").parse()?,
                value: Bytes::from_static(&[1]),
            })
        })
        .collect::<Result<Vec<_>, ng_proto_mc::error::Error>>()?;
    let plan = WritePlan::new(limits(), &specs)?;
    assert_eq!(plan.frames().len(), 2);
    Ok(())
}

#[test]
fn overlapping_native_writes_are_rejected_after_legacy_alias_canonicalization() -> TestResult {
    let mut bounds = limits();
    bounds.format = Format::OneE;
    bounds.addressing = Addressing::Legacy;
    let writes = [
        WriteSpec {
            address: "M100".parse()?,
            value: Bytes::from_static(&[1]),
        },
        WriteSpec {
            address: "L100".parse()?,
            value: Bytes::from_static(&[0]),
        },
    ];
    assert!(WritePlan::new(bounds, &writes).is_err());
    Ok(())
}

#[test]
fn legacy_global_plan_splits_words_and_bits_without_losing_original_positions() -> TestResult {
    for bits in [false, true] {
        let config = Limits {
            format: Format::OneE,
            addressing: Addressing::Legacy,
            batch_words: 256,
            batch_bits: 256,
            ..limits()
        };
        let prefix = if bits { "M" } else { "D" };
        let specs = (0..257)
            .rev()
            .map(|head| spec(&format!("{prefix}{head}"), if bits { 1 } else { 2 }))
            .collect::<Result<Vec<_>, _>>()?;
        let plan = ReadPlan::new(config, &specs)?;
        assert_eq!(plan.frames().len(), 2);
        for (frame, (head, points)) in plan.frames().iter().zip([(0, 256), (256, 1)]) {
            let ReadFrame::Batch(batch) = frame else {
                return Err("legacy plan invented a random service".into());
            };
            assert_eq!((batch.address.head, batch.points), (head, points));
        }
        let replies = if bits {
            vec![
                ReadReply::Data(Bytes::from(vec![0x10; 128])),
                ReadReply::Data(Bytes::from_static(&[0x10])),
            ]
        } else {
            vec![
                ReadReply::Data(Bytes::from(
                    (1000u16..1256)
                        .flat_map(u16::to_le_bytes)
                        .collect::<Vec<_>>(),
                )),
                ReadReply::Data(Bytes::from(1256u16.to_le_bytes().to_vec())),
            ]
        };
        let projected = plan.project(&replies);
        assert_eq!(projected.len(), 257);
        for (index, value) in projected.iter().enumerate() {
            let head = 256 - index;
            let expected = if bits {
                vec![u8::from(head.is_multiple_of(2))]
            } else {
                (1000 + u16::try_from(head)?).to_le_bytes().to_vec()
            };
            assert_eq!(value.status, ReadStatus::Success);
            assert_eq!(value.value.as_deref(), Some(expected.as_slice()));
        }
    }
    Ok(())
}

#[test]
fn a_larger_caller_cap_cannot_expand_the_legacy_native_byte_count() -> TestResult {
    let config = Limits {
        format: Format::OneE,
        addressing: Addressing::Legacy,
        batch_words: 512,
        batch_bits: 512,
        ..limits()
    };
    let specs = (0..257)
        .map(|head| spec(&format!("D{head}"), 2))
        .collect::<Result<Vec<_>, _>>()?;
    let plan = ReadPlan::new(config, &specs)?;
    assert_eq!(plan.frames().len(), 2);
    let counts = plan
        .frames()
        .iter()
        .map(|frame| match frame {
            ReadFrame::Batch(batch) => batch.points,
            ReadFrame::Random(_) => 0,
        })
        .collect::<Vec<_>>();
    assert_eq!(counts, [256, 1]);
    Ok(())
}

#[test]
fn invalid_original_legacy_spans_remain_errors_before_merge_selection() -> TestResult {
    let config = Limits {
        format: Format::OneE,
        addressing: Addressing::Legacy,
        batch_words: 256,
        batch_bits: 256,
        ..limits()
    };
    assert!(matches!(
        ReadPlan::new(config, &[spec("D4294967295", 4)?]),
        Err(ng_proto_mc::error::Error::Field {
            field: "complete device span",
            ..
        })
    ));
    Ok(())
}
