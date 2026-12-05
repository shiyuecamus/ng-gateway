//! Independent unmodified pymcprotocol request builders versus the admitted native services.

use bytes::Bytes;
use ng_proto_mc::{
    command::{pack_bits, Access, Batch},
    device::{Address, Addressing},
    error::Error as ErrorError,
    frame::{Format, Route},
    random::{BitWrite, BitWriteItem, Item, Read, Width, Write, WriteItem},
};
use std::{error::Error, str};

#[test]
fn native_services_match_all_original_python_request_oracles() -> Result<(), Box<dyn Error>> {
    let route = Route {
        network: 0,
        pc: 0xff,
        module_io: 0x03ff,
        station: 0,
    };
    let mut count = 0;
    for row in include_str!("fixtures/pymcprotocol-requests.tsv").lines() {
        let fields = row.split('\t').collect::<Vec<_>>();
        assert_eq!(fields.len(), 4);
        let format = if fields[0] == "3e" {
            Format::ThreeE
        } else {
            Format::FourE
        };
        let addressing = if fields[1] == "iQ-R" {
            Addressing::Extended
        } else {
            Addressing::Standard
        };
        let serial = (format == Format::FourE).then_some(0x1234);
        let raw = match fields[2] {
            "readWords" | "readBits" | "writeWords" | "writeBits" => {
                let bits = fields[2].ends_with("Bits");
                let write = fields[2].starts_with("write");
                let batch = Batch {
                    address: if bits { "M100" } else { "D100" }.parse()?,
                    addressing,
                    access: if bits { Access::Bits } else { Access::Words },
                    points: if bits { 3 } else { 2 },
                };
                let data = if bits {
                    pack_bits(&[true, false, true])?
                } else {
                    Bytes::from_static(&[0x34, 0x12, 0xfe, 0xff])
                };
                batch.encode(
                    batch.expectation(format, route, serial, write)?,
                    16,
                    write.then_some(data.as_ref()),
                    4096,
                )?
            }
            "randomRead" => Read {
                addressing,
                words: vec!["D100".parse()?, "D200".parse()?],
                double_words: vec!["D300".parse()?],
            }
            .encode(format, route, serial, 16, 192, 4096)?,
            "randomWrite" => {
                let words = ["D100", "D200"]
                    .into_iter()
                    .zip([
                        Bytes::from_static(&[0x34, 0x12]),
                        Bytes::from_static(&[0xfe, 0xff]),
                    ])
                    .map(|(address, value)| {
                        Ok(WriteItem {
                            item: Item {
                                address: address.parse::<Address>()?,
                                width: Width::Word,
                            },
                            value,
                        })
                    })
                    .collect::<Result<Vec<_>, ErrorError>>()?;
                Write {
                    addressing,
                    words,
                    double_words: vec![WriteItem {
                        item: Item {
                            address: "D300".parse()?,
                            width: Width::DoubleWord,
                        },
                        value: Bytes::from_static(&[0x78, 0x56, 0x34, 0x12]),
                    }],
                }
                .encode(format, route, serial, 16, 1920, 4096)?
            }
            "randomBits" => {
                let addresses = if addressing == Addressing::Extended {
                    ["LTS0", "LTC1"]
                } else {
                    ["M50", "Y2F"]
                };
                let items = addresses
                    .into_iter()
                    .zip([false, true])
                    .map(|(address, value)| {
                        Ok(BitWriteItem {
                            address: address.parse()?,
                            value,
                        })
                    })
                    .collect::<Result<Vec<_>, ErrorError>>()?;
                BitWrite { addressing, items }.encode(format, route, serial, 16, 188, 4096)?
            }
            _ => return Err("unknown independent oracle service".into()),
        };
        let expected = fields[3]
            .as_bytes()
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| Ok(u8::from_str_radix(str::from_utf8(pair)?, 16)?))
            .collect::<Result<Vec<_>, Box<dyn Error>>>()?;
        assert_eq!(
            raw.as_ref(),
            expected,
            "{} {} {}",
            fields[0],
            fields[1],
            fields[2]
        );
        count += 1;
    }
    assert_eq!(count, 42);
    Ok(())
}
