//! Independent native memory/wire vectors, missing-result projection and bounded replay.

use bytes::{Bytes, BytesMut};
use chrono::{Duration as CalendarDuration, NaiveDate};
use ng_proto_s7::{
    address::Address,
    error::Error,
    negotiation::{ConnectionOffer, Setup},
    pdu::Pdu,
    planner::{PlannerConfig, ReadBatch, ReadPlan, ReadStatus, WritePlan},
    scalar::{Area, ReturnCode, ScalarType},
    transaction::Transactions,
    transport::{data_packets, Packet, Tpdu},
    value::Value,
    variable::{read_items, read_request, write_request, Variable},
};
use std::{
    error::Error as StdError,
    ptr,
    time::{Duration, Instant},
};

type TestResult = Result<(), Box<dyn StdError>>;

fn config(pdu: u16) -> PlannerConfig {
    PlannerConfig {
        s7_pdu_len: pdu,
        maximum_logical_items: 100_000,
        maximum_group_items: 4096,
        maximum_result_bytes: 8 * 1024 * 1024,
        maximum_batches: 4096,
        gap_bytes: None,
        max_items_per_request: None,
        area_switch_penalty_bytes: None,
    }
}

fn variable(address: &str) -> Result<Variable, Error> {
    Variable::try_from(&address.parse::<Address>()?)
}

/// Independent AckData bodies from an image that changes between ReadVar requests.
#[test]
fn dynamic_dwords_come_from_one_response_at_every_negotiated_boundary() -> TestResult {
    for (pdu, count) in [(240, 56usize), (480, 116), (960, 236)] {
        let inputs = (0..count)
            .map(|i| variable(&format!("DB1.DWORD{}", i * 4)))
            .collect::<Result<Vec<_>, _>>()?;
        let plan = ReadPlan::new(&config(pdu), &inputs)?;
        for versions in [[65_535u32, 65_536], [65_536, 65_535], [65_535, 65_535]] {
            let mut responses = Vec::new();
            for (number, batch) in plan.batches.iter().enumerate() {
                assert!(read_request(batch)?.len() <= usize::from(pdu));
                let mut image = vec![0; count * 4];
                image[(count - 1) * 4..].copy_from_slice(&versions[number % 2].to_be_bytes());
                let mut raw = Vec::new();
                for item in batch {
                    let start = item.byte_address as usize;
                    let len = item.byte_len();
                    raw.extend_from_slice(&[0xff, 4]);
                    raw.extend_from_slice(&u16::try_from(len * 8)?.to_be_bytes());
                    raw.extend_from_slice(&image[start..start + len]);
                }
                assert!(raw.len() + 14 <= usize::from(pdu));
                responses.push(ReadBatch::Payload(raw.into()));
            }
            let observations = plan.merge_typed(&responses, |item, sources| {
                (item, sources.batches().collect::<Vec<_>>())
            });
            let (item, sources) = observations.iter().last().ok_or("no observations")?;
            assert!(
                matches!(item.value, Some(Value::DWord(65_535 | 65_536))),
                "PDU {pdu}: {item:?}"
            );
            assert_eq!(sources.len(), 1);
            assert_eq!(item.value, Some(Value::DWord(versions[sources[0] % 2])));
        }
    }
    Ok(())
}

/// Independent AckData fixture, excluding transport.
fn ack(reference: u16, function: u8, count: u8, data: &[u8], status: u16) -> Bytes {
    let mut raw = vec![0x32, 3, 0, 0];
    raw.extend_from_slice(&reference.to_be_bytes());
    raw.extend_from_slice(&[0, 2]);
    raw.extend_from_slice(&(data.len() as u16).to_be_bytes());
    raw.extend_from_slice(&status.to_be_bytes());
    raw.extend_from_slice(&[function, count]);
    raw.extend_from_slice(data);
    Bytes::from(raw)
}

#[test]
fn siemens_datetime_dtl_and_duration_vectors_have_exact_native_layout() -> TestResult {
    let date_time = NaiveDate::from_ymd_opt(2010, 9, 29)
        .ok_or("date")?
        .and_hms_milli_opt(10, 54, 21, 123)
        .ok_or("time")?;
    let dtl = NaiveDate::from_ymd_opt(2026, 10, 14)
        .ok_or("date")?
        .and_hms_nano_opt(15, 6, 7, 123_456_789)
        .ok_or("time")?;
    let vectors = [
        (
            Value::DateTime(date_time),
            vec![0x10, 0x09, 0x29, 0x10, 0x54, 0x21, 0x12, 0x34],
        ),
        (
            Value::DateTimeLong(dtl),
            vec![0x07, 0xea, 10, 14, 4, 15, 6, 7, 0x07, 0x5b, 0xcd, 0x15],
        ),
        (
            Value::Time(CalendarDuration::milliseconds(-1000)),
            vec![0xff, 0xff, 0xfc, 0x18],
        ),
        (
            Value::S5Time(CalendarDuration::milliseconds(12_000)),
            vec![0x11, 0x20],
        ),
        (Value::Counter(42), vec![0x00, 0x42]),
        (Value::String("é".into()), vec![254, 1, 0xe9]),
        (
            Value::WString("😀".into()),
            vec![0, 254, 0, 2, 0xd8, 0x3d, 0xde, 0],
        ),
    ];
    for (value, expected) in vectors {
        let mut actual = BytesMut::new();
        value.encode(&mut actual)?;
        assert_eq!(actual.as_ref(), expected);
        assert_eq!(value.encoded_len(), expected.len());
        assert_eq!(Value::decode(value.scalar_type(), &expected)?, value);
    }
    Ok(())
}

#[test]
fn unrepresentable_values_fail_before_mutating_output() -> TestResult {
    let invalid = [
        Value::Char('中'),
        Value::String("x".repeat(255)),
        Value::String("中".into()),
        Value::Counter(-1),
        Value::Counter(1000),
        Value::S5Time(CalendarDuration::milliseconds(5)),
        Value::S5Time(CalendarDuration::milliseconds(9_990_001)),
        Value::Real(f32::INFINITY),
        Value::Time(CalendarDuration::milliseconds(i64::from(i32::MAX) + 1)),
        Value::Time(CalendarDuration::microseconds(1)),
    ];
    for value in invalid {
        let mut output = BytesMut::from(&b"original"[..]);
        assert!(value.encode(&mut output).is_err());
        assert_eq!(&output[..], b"original");
    }
    assert!(Value::decode(ScalarType::Counter, &[0x00, 0xfa]).is_err());
    assert!(Value::decode(ScalarType::S5Time, &[0xc0, 0]).is_err());
    assert!(Value::decode(ScalarType::WString, &[0, 1, 0, 2, 0, 1, 0, 2]).is_err());
    Ok(())
}

#[test]
fn timer_and_counter_indices_and_bit_lengths_are_not_byte_offsets() -> TestResult {
    for (address, wire_type, area) in [("T10", 0x1d, 0x1d), ("C10", 0x1c, 0x1c)] {
        let raw = read_request(&[variable(address)?])?;
        assert_eq!(
            &raw[12..],
            &[0x12, 10, 0x10, wire_type, 0, 1, 0, 0, area, 0, 0, 10]
        );
    }
    let write = write_request(&[(variable("DB1.X10.3")?, &[1])])?;
    assert_eq!(&write[21..24], &[0, 0, 83]);
    assert_eq!(&write[24..], &[0, 3, 0, 1, 1]);
    let items = read_items(&[0xff, 3, 0, 1, 1, 0, 0xff, 4, 0, 8, 0x7f], 2)?;
    assert_eq!(items[0].data, &[1]);
    assert_eq!(items[1].data, &[0x7f]);
    assert!(read_items(&[0xff, 4, 0, 7, 1], 1).is_err());
    assert!(read_items(&[0xff, 4, 0, 8, 1, 0], 1).is_err());
    Ok(())
}

#[test]
fn coalesced_reads_preserve_original_positions_and_missing_batches_are_never_success() -> TestResult
{
    let originals = [variable("DB1.W2")?, variable("DB1.W0")?];
    let plan = ReadPlan::new(&config(240), &originals)?;
    assert_eq!(plan.batches.len(), 1);
    assert_eq!(plan.batches[0].len(), 1);
    let payload = Bytes::from_static(&[0xff, 4, 0, 32, 0x11, 0x22, 0x33, 0x44]);
    let results = plan
        .clone()
        .merge_typed(&[ReadBatch::Payload(payload)], |item, _| item);
    let merged: Vec<_> = results.iter().collect();
    assert_eq!(merged[0].value, Some(Value::Word(0x3344)));
    assert_eq!(merged[1].value, Some(Value::Word(0x1122)));
    for responses in [
        vec![],
        vec![ReadBatch::Unavailable],
        vec![ReadBatch::Payload(Bytes::new())],
    ] {
        let merged = plan.clone().merge_typed(&responses, |item, _| item);
        assert_eq!(merged.iter().len(), originals.len());
        assert!(merged.iter().all(
            |item| item.value.is_none() && item.status != ReadStatus::Peer(ReturnCode::Success)
        ));
    }
    let rejected = plan.clone().merge_typed(
        &[ReadBatch::Payload(Bytes::from_static(&[0xe1, 0, 0, 4]))],
        |item, _| item,
    );
    let header = plan.merge_typed(&[ReadBatch::HeaderRejected(0xabcd)], |item, _| item);
    let header = header.iter().next().ok_or("missing header result")?;
    assert_eq!(header.status, ReadStatus::HeaderRejected(0xabcd));
    assert!(header.value.is_none());
    assert_eq!(
        rejected
            .iter()
            .next()
            .ok_or("missing rejected result")?
            .status,
        ReadStatus::Peer(ReturnCode::Unknown(0xe1))
    );
    Ok(())
}

/// Logical aliases observe one peer value and share the complete response provenance.
#[test]
fn same_address_aliases_share_one_planned_observation() -> TestResult {
    let address = variable("DB1.W10")?;
    let mut limits = config(960);
    limits.max_items_per_request = Some(20);
    let originals = [address; 21];
    let plan = ReadPlan::new(&limits, &originals)?;
    assert_eq!(plan.batches.iter().map(Vec::len).sum::<usize>(), 1);
    let value = ReadBatch::Payload(Bytes::from_static(&[0xff, 4, 0, 16, 0, 7]));
    let merged = plan.merge_typed(&[value], |item, sources| {
        (item, sources.batches().collect::<Vec<_>>())
    });
    assert_eq!(merged.iter().len(), originals.len());
    let first = merged.iter().next().ok_or("missing projected alias")?;
    assert_eq!(first.0.value, Some(Value::Word(7)));
    assert_eq!(first.1, [0]);
    assert!(merged.iter().all(|alias| ptr::eq(first, alias)));
    limits.maximum_logical_items = 20;
    assert!(matches!(
        ReadPlan::new(&limits, &originals),
        Err(Error::Capacity {
            resource: "operation variables",
            ..
        })
    ));
    limits.maximum_logical_items = 21;
    limits.maximum_result_bytes = 41;
    assert!(matches!(
        ReadPlan::new(&limits, &originals),
        Err(Error::Capacity {
            resource: "operation memory",
            ..
        })
    ));
    Ok(())
}

/// Overlapping aligned views share a range and split aliases share failures.
#[test]
fn overlapping_reads_and_split_aliases_keep_exact_projection() -> TestResult {
    let start = variable("DB1.W0")?;
    let plan = ReadPlan::new(
        &config(240),
        &[
            Variable { count: 2, ..start },
            Variable {
                count: 2,
                byte_address: 2,
                ..start
            },
        ],
    )?;
    assert_eq!(plan.batches[0].len(), 1);
    let merged = plan.merge(&[ReadBatch::Payload(Bytes::from_static(&[
        0xff, 4, 0, 48, 1, 2, 3, 4, 5, 6,
    ]))]);
    assert_eq!(
        merged
            .iter()
            .map(|item| item.data.as_ref())
            .collect::<Vec<_>>(),
        [&[1, 2, 3, 4][..], &[3, 4, 5, 6][..]],
    );

    let wide = variable("DB1.WSTRING512")?;
    let plan = ReadPlan::new(&config(240), &[wide; 2])?;
    assert_eq!(
        plan.batches
            .iter()
            .flatten()
            .map(|item| item.byte_len())
            .sum::<usize>(),
        wide.byte_len()
    );
    let mut memory = BytesMut::new();
    Value::WString("😀".into()).encode(&mut memory)?;
    memory.resize(wide.byte_len(), 0);
    let mut responses = Vec::new();
    for batch in &plan.batches {
        let mut raw = Vec::new();
        for (index, item) in batch.iter().enumerate() {
            let offset = (item.byte_address - wide.byte_address) as usize;
            let bytes = item.byte_len();
            raw.extend_from_slice(&[0xff, 4]);
            raw.extend_from_slice(&((bytes * 8) as u16).to_be_bytes());
            raw.extend_from_slice(&memory[offset..offset + bytes]);
            if bytes % 2 != 0 && index + 1 < batch.len() {
                raw.push(0);
            }
        }
        responses.push(ReadBatch::Payload(Bytes::from(raw)));
    }
    let decoded = plan.clone().merge_typed(&responses, |item, _| item);
    assert!(decoded
        .iter()
        .all(|item| item.value == Some(Value::WString("😀".into()))
            && item.status == ReadStatus::Segmented));
    responses.pop();
    let missing = plan.merge_typed(&responses, |item, _| item);
    assert!(missing
        .iter()
        .all(|item| item.value.is_none() && item.status == ReadStatus::Missing));
    Ok(())
}

#[test]
fn composite_memory_and_large_reads_split_under_both_wire_limits() -> TestResult {
    for address in ["DB1.DTL0", "DB1.STRING0", "DB1.WSTRING0"] {
        let original = variable(address)?;
        let plan = ReadPlan::new(&config(240), &[original])?;
        let mut offset = 0;
        for batch in &plan.batches {
            assert!(read_request(batch)?.len() <= 240);
            for variable in batch {
                assert_eq!(variable.transport_size, ScalarType::Byte);
                assert_eq!(variable.byte_address, offset as u32);
                offset += variable.byte_len();
                assert!(14 + 4 + variable.byte_len() <= 240);
            }
        }
        assert_eq!(offset, original.byte_len());
    }
    let mut variable = variable("DB1.B0")?;
    variable.count = 2000;
    let plan = ReadPlan::new(&config(240), &[variable])?;
    assert!(plan.batches.len() > 1);
    let mut restricted = config(240);
    restricted.maximum_batches = 1;
    assert!(ReadPlan::new(&restricted, &[variable]).is_err());
    let oversized = [(
        Variable {
            transport_size: ScalarType::Byte,
            count: 300,
            ..variable
        },
        Bytes::from(vec![0; 300]),
    )];
    assert!(WritePlan::new(&config(240), &oversized).is_err());
    Ok(())
}

#[test]
fn max_wire_items_and_region_penalties_are_real_frame_budgets() -> TestResult {
    let originals: Vec<_> = (0..6)
        .map(|index| Variable {
            transport_size: ScalarType::Byte,
            count: 1,
            db_number: 1,
            area: Area::DB,
            byte_address: index * 10,
            bit_index: 0,
        })
        .collect();
    let mut limited = config(240);
    limited.max_items_per_request = Some(2);
    assert_eq!(ReadPlan::new(&limited, &originals)?.batches.len(), 3);
    let regions = [
        originals[0],
        Variable {
            db_number: 2,
            ..originals[1]
        },
    ];
    let baseline = ReadPlan::new(&config(240), &regions)?.batches.len();
    let mut penalty = config(240);
    penalty.area_switch_penalty_bytes = Some(240);
    assert!(ReadPlan::new(&penalty, &regions)?.batches.len() > baseline);
    Ok(())
}

#[test]
fn original_deadlines_response_shapes_and_unknown_rejection_words_keep_ownership() -> TestResult {
    let now = Instant::now();
    let raw = write_request(&[(variable("DB1.W0")?, &[0, 1])])?;
    let mut owner = Transactions::new(2, 240)?;
    let (first, _) = owner.prepare(raw.clone(), now, now + Duration::from_secs(1))?;
    owner.sent(first)?;
    assert!(owner.receive(&ack(first, 4, 1, &[0xff], 0), now).is_err());
    assert_eq!(
        owner.receive(&ack(first, 5, 1, &[], 0xabcd), now)?,
        Some(first)
    );
    assert!(owner.deadline().is_none());
    let (second, _) = owner.prepare(raw, now, now + Duration::from_secs(2))?;
    owner.sent(second)?;
    assert_ne!(first, second);
    assert_eq!(owner.receive(&ack(first, 5, 1, &[0xff], 0), now)?, None);
    assert_eq!(owner.expire(now + Duration::from_secs(2)), vec![second]);
    assert_eq!(
        owner.receive(&ack(second, 5, 1, &[0xff], 0), now + Duration::from_secs(2))?,
        None
    );
    assert!(owner.deadline().is_none());
    Ok(())
}

#[test]
fn exhausted_association_never_reuses_a_reference_or_replays_a_command() -> TestResult {
    let now = Instant::now();
    let raw = write_request(&[(variable("DB1.W0")?, &[0, 1])])?;
    let mut owner = Transactions::new(1, 240)?;
    for expected in 1..=u16::MAX {
        let (reference, payload) =
            owner.prepare(raw.clone(), now, now + Duration::from_secs(30))?;
        assert_eq!(reference, expected);
        assert_eq!(Pdu::try_from(payload.as_ref())?.reference(), expected);
        owner.sent(reference)?;
        assert_eq!(
            owner.receive(&ack(reference, 5, 1, &[0xff], 0), now)?,
            Some(reference)
        );
    }
    assert!(matches!(
        owner.prepare(raw, now, now + Duration::from_secs(30)),
        Err(Error::Capacity {
            resource: "association references",
            ..
        })
    ));
    assert!(owner.deadline().is_none());
    Ok(())
}

#[test]
fn offers_and_wire_mutations_fail_closed_without_cross_frame_consumption() -> TestResult {
    let offer = ConnectionOffer {
        reference: 0x1234,
        source: 0x0100.into(),
        destination: 0x0302.into(),
        size_exponent: 10,
    };
    let mut cc = offer.encode()?.to_vec();
    cc[5] = 0xd0;
    cc[6..8].copy_from_slice(&[0x12, 0x34]);
    cc[8..10].copy_from_slice(&[0, 1]);
    assert_eq!(offer.accept(&cc)?, 1024);
    for index in [6, 10, 13, 17, 21] {
        let mut bad = cc.clone();
        bad[index] ^= 0x7f;
        assert!(offer.accept(&bad).is_err());
    }
    let setup = Setup {
        amq_caller: 1,
        amq_callee: 1,
        pdu_len: 240,
    };
    let request = setup.request(0)?;
    let packets = data_packets(&request, 128)?;
    for length in 0..packets.len() {
        assert!(Packet::decode(&packets[..length], 128).is_err());
    }
    let Tpdu::Data { end, payload } = Packet::decode(&packets, 128)?.tpdu else {
        return Err("DT".into());
    };
    assert!(end);
    assert_eq!(payload, request);
    Ok(())
}

#[test]
fn native_group_capacity_applies_after_global_alias_projection() -> TestResult {
    let mut bounds = config(240);
    let original = variable("DB1.DWORD0")?;
    for count in [4095, 4096, 4097, 10_000, 100_000] {
        let aliases = vec![original; count];
        let plan = ReadPlan::new(&bounds, &aliases)?;
        assert_eq!(plan.batches.len(), 1);
        assert_eq!(plan.batches[0].len(), 1);
        assert_eq!(plan.batches[0][0].byte_len(), 4);
        let bytes = Bytes::from_static(&[0xff, 4, 0, 32, 0, 1, 0, 0]);
        let result = plan.merge_typed(&[ReadBatch::Payload(bytes)], |value, _| value);
        let first = result.iter().next().ok_or("no alias")?;
        assert_eq!(result.iter().len(), count);
        assert_eq!(first.value, Some(Value::DWord(65_536)));
        assert!(result.iter().all(|item| ptr::eq(item, first)));
    }
    let sparse = (0..10_000)
        .map(|i| Variable {
            byte_address: i * 8,
            ..original
        })
        .collect::<Vec<_>>();
    for (count, frames) in [(4095, 216), (4096, 216), (4097, 217), (10_000, 528)] {
        let plan = ReadPlan::new(&bounds, &sparse[..count])?;
        assert_eq!(plan.batches.len(), frames);
        for batch in &plan.batches {
            let group = batch[0].byte_address / (4096 * 8);
            assert!(batch
                .iter()
                .all(|item| item.byte_address / (4096 * 8) == group));
            assert!(read_request(batch)?.len() <= 240);
        }
        assert_eq!(plan.batches.iter().map(Vec::len).sum::<usize>(), count);
    }
    bounds.maximum_batches = 216;
    assert!(matches!(
        ReadPlan::new(&bounds, &sparse[..4097]),
        Err(Error::Capacity {
            resource: "read batches",
            ..
        })
    ));
    bounds.maximum_logical_items = 4096;
    assert!(matches!(
        ReadPlan::new(&bounds, &vec![original; 4097]),
        Err(Error::Capacity {
            resource: "operation variables",
            ..
        })
    ));
    Ok(())
}
