//! Borrowed allocation preflight for the generated BaseCommand schema.
use crate::error::ConnectionError;
use prost::encoding::{decode_key, decode_varint, skip_field, DecodeContext, WireType};
use std::io;

struct Field {
    tag: u32,
    wire: WireField,
    repeated: Option<(usize, usize)>,
}

enum WireField {
    Buffer,
    Int64,
    Nested { child: usize, box_bytes: usize },
}

include!(concat!(env!("OUT_DIR"), "/pulsar.command_capacity.rs"));

fn overflow() -> io::Error {
    io::ErrorKind::OutOfMemory.into()
}

fn delimited<'a>(wire: &mut &'a [u8]) -> Result<&'a [u8], ConnectionError> {
    let length = usize::try_from(decode_varint(wire)?)
        .map_err(|_| ConnectionError::Decoding("invalid command field extent".into()))?;
    let input = *wire;
    let (value, rest) = input
        .split_at_checked(length)
        .ok_or_else(|| ConnectionError::Decoding("invalid command field extent".into()))?;
    *wire = rest;
    Ok(value)
}

fn message_capacity(mut wire: &[u8], shape: usize, depth: usize) -> Result<usize, ConnectionError> {
    if depth > 100 {
        return Err(ConnectionError::Decoding(
            "command metadata nesting limit exceeded".into(),
        ));
    }
    let fields = SHAPES[shape];
    let mut counts = [0usize; REPEATED_SLOTS];
    let mut capacity = 0usize;
    while !wire.is_empty() {
        let (tag, kind) = decode_key(&mut wire)?;
        let Ok(index) = fields.binary_search_by_key(&tag, |field| field.tag) else {
            skip_field(kind, tag, &mut wire, DecodeContext::default())?;
            continue;
        };
        let field = &fields[index];
        let elements = match (&field.wire, kind) {
            (WireField::Buffer, WireType::LengthDelimited) => {
                let length = delimited(&mut wire)?.len();
                if length != 0 {
                    // Include the borrowed-to-owned copy, vector growth overlap,
                    // and the pinned small byte-vector minimum.
                    let bytes = length
                        .checked_mul(4)
                        .and_then(|bytes| bytes.checked_add(8))
                        .ok_or_else(overflow)?;
                    capacity = capacity.checked_add(bytes).ok_or_else(overflow)?;
                }
                1
            }
            (WireField::Int64, WireType::Varint) => {
                decode_varint(&mut wire)?;
                1
            }
            (WireField::Int64, WireType::LengthDelimited) => {
                let mut packed = delimited(&mut wire)?;
                let mut count = 0usize;
                while !packed.is_empty() {
                    decode_varint(&mut packed)?;
                    count = count.checked_add(1).ok_or_else(overflow)?;
                }
                count
            }
            (WireField::Nested { child, box_bytes }, WireType::LengthDelimited) => {
                let nested = message_capacity(delimited(&mut wire)?, *child, depth + 1)?;
                capacity = capacity
                    .checked_add(nested)
                    .and_then(|bytes| bytes.checked_add(*box_bytes))
                    .ok_or_else(overflow)?;
                1
            }
            _ => {
                // Full Prost decode reports a known field with the wrong wire type.
                skip_field(kind, tag, &mut wire, DecodeContext::default())?;
                continue;
            }
        };
        if let Some((slot, _)) = field.repeated {
            counts[slot] = counts[slot].checked_add(elements).ok_or_else(overflow)?;
        }
    }
    for (slot, width) in fields.iter().filter_map(|field| field.repeated) {
        let count = counts[slot];
        if count != 0 {
            // Covers Vec growth and the old plus new backing at a resize.
            let bytes = count
                .checked_mul(3)
                .map(|slots| slots.max(4))
                .and_then(|slots| slots.checked_mul(width))
                .ok_or_else(overflow)?;
            capacity = capacity.checked_add(bytes).ok_or_else(overflow)?;
        }
    }
    Ok(capacity)
}

pub(super) fn capacity(wire: &[u8]) -> Result<usize, ConnectionError> {
    message_capacity(wire, BASE_COMMAND, 0)
}
