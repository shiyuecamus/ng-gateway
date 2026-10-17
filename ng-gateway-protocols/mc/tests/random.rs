//! Original random group count/width/order and complete footprint qualification.

use bytes::Bytes;
use ng_proto_mc::{
    device::Addressing,
    frame::{Format, Route},
    random::{Item, Read, Width, Write, WriteItem},
};
use std::error::Error;

type TestResult = Result<(), Box<dyn Error>>;
fn route() -> Route {
    Route {
        network: 0,
        pc: 0xff,
        module_io: 0x03ff,
        station: 0,
    }
}

#[test]
fn modern_random_read_keeps_original_word_dword_groups_and_zero_copy_projection() -> TestResult {
    let read = Read {
        addressing: Addressing::Standard,
        words: vec!["D100".parse()?],
        double_words: vec!["D200".parse()?],
    };
    let raw = read.encode(Format::ThreeE, route(), None, 10, 192, 64)?;
    assert_eq!(
        &raw[11..],
        &[3, 4, 0, 0, 1, 1, 100, 0, 0, 0xa8, 200, 0, 0, 0xa8]
    );
    let values = read.project(Bytes::from_static(&[1, 2, 3, 4, 5, 6]))?;
    assert_eq!(&values[0][..], &[1, 2]);
    assert_eq!(&values[1][..], &[3, 4, 5, 6]);
    assert!(read.project(Bytes::from_static(&[1, 2, 3, 4, 5])).is_err());
    assert!(read
        .project(Bytes::from_static(&[1, 2, 3, 4, 5, 6, 7]))
        .is_err());
    Ok(())
}

#[test]
fn extended_long_devices_use_one_native_device_for_each_dword() -> TestResult {
    let read = Read {
        addressing: Addressing::Extended,
        words: vec![],
        double_words: vec!["LTN0".parse()?, "LCN4294967295".parse()?],
    };
    let raw = read.encode(Format::FourE, route(), Some(0x1234), 10, 192, 64)?;
    assert_eq!(
        &raw[15..],
        &[3, 4, 2, 0, 0, 2, 0, 0, 0, 0, 0x52, 0, 0xff, 0xff, 0xff, 0xff, 0x56, 0]
    );
    assert!(Item {
        address: "LTN0".parse()?,
        width: Width::Word
    }
    .qualify(Addressing::Extended)
    .is_err());
    assert!(Item {
        address: "D4294967295".parse()?,
        width: Width::DoubleWord
    }
    .qualify(Addressing::Extended)
    .is_err());
    assert!(Item {
        address: "M16777185".parse()?,
        width: Width::DoubleWord
    }
    .qualify(Addressing::Standard)
    .is_err());
    Ok(())
}

#[test]
fn random_write_validates_entire_native_values_before_emitting_any_frame() -> TestResult {
    let word = WriteItem {
        item: Item {
            address: "D100".parse()?,
            width: Width::Word,
        },
        value: Bytes::from_static(&[0x34, 0x12]),
    };
    let dword = WriteItem {
        item: Item {
            address: "LTN0".parse()?,
            width: Width::DoubleWord,
        },
        value: Bytes::from_static(&[1, 2, 3, 4]),
    };
    let write = Write {
        addressing: Addressing::Extended,
        words: vec![word.clone()],
        double_words: vec![dword],
    };
    let raw = write.encode(Format::ThreeE, route(), None, 10, 192, 64)?;
    assert_eq!(
        &raw[11..],
        &[2, 0x14, 2, 0, 1, 1, 100, 0, 0, 0, 0xa8, 0, 0x34, 0x12, 0, 0, 0, 0, 0x52, 0, 1, 2, 3, 4]
    );
    let invalid = Write {
        addressing: Addressing::Extended,
        words: vec![WriteItem {
            value: Bytes::from_static(&[1]),
            ..word
        }],
        double_words: vec![],
    };
    assert!(invalid
        .encode(Format::ThreeE, route(), None, 10, 192, 64)
        .is_err());
    assert!(write
        .encode(Format::ThreeE, route(), None, 10, 1, 64)
        .is_err());
    Ok(())
}

#[test]
fn native_counts_are_not_truncated_or_inferred_from_a_response() -> TestResult {
    let read = Read {
        addressing: Addressing::Standard,
        words: vec!["D0".parse()?; 256],
        double_words: vec![],
    };
    assert!(read
        .encode(Format::ThreeE, route(), None, 10, 510, 4096)
        .is_err());
    assert!(read.project(Bytes::from(vec![0; 512])).is_err());
    let read = Read {
        addressing: Addressing::Standard,
        words: vec!["D0".parse()?],
        double_words: vec![],
    };
    assert!(read
        .encode(Format::OneE, route(), None, 10, 192, 64)
        .is_err());
    Ok(())
}
