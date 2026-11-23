// OPCUA for Rust
// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2017-2024 Adam Lock

//! Contains the implementation of `Guid`.

use std::{
    fmt,
    io::{Read, Write},
    str::FromStr,
};

use uuid::Uuid;

use crate::encoding::*;

/// A Guid is a 16 byte Globally Unique Identifier.
#[derive(Eq, PartialEq, Clone, Copy)]
pub struct Guid {
    uuid: Uuid,
}

// Explicit implementation of hash to avoid any issues
// when implementing Equivalent elsewhere.
impl std::hash::Hash for Guid {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.uuid.as_bytes().hash(state);
    }
}

impl From<Guid> for Uuid {
    fn from(value: Guid) -> Self {
        value.uuid
    }
}

impl UaNullable for Guid {
    fn is_ua_null(&self) -> bool {
        self.uuid.is_nil()
    }
}

#[cfg(feature = "json")]
mod json {
    use std::io::{Read, Write};
    use std::str::FromStr;

    use crate::{json::*, Error};

    use super::Guid;

    impl JsonEncodable for Guid {
        fn encode(
            &self,
            stream: &mut JsonStreamWriter<&mut dyn Write>,
            _ctx: &crate::json::Context<'_>,
        ) -> super::EncodingResult<()> {
            Ok(stream.string_value(&self.uuid.to_string())?)
        }
    }

    impl JsonDecodable for Guid {
        fn decode(
            stream: &mut JsonStreamReader<&mut dyn Read>,
            _ctx: &Context<'_>,
        ) -> super::EncodingResult<Self> {
            let s = stream.next_str()?;
            let guid = Guid::from_str(s).map_err(Error::decoding)?;
            Ok(guid)
        }
    }
}

#[cfg(feature = "xml")]
mod xml {
    use std::{
        io::{Read, Write},
        str::FromStr,
    };
    use {crate::xml::encoding::*, crate::EncodingResult, crate::Error};

    use super::Guid;

    impl XmlType for Guid {
        const TAG: &'static str = "Guid";
    }

    impl XmlEncodable for Guid {
        fn encode(
            &self,
            writer: &mut opcua_xml::encoding::writer::XmlStreamWriter<&mut dyn Write>,
            ctx: &crate::Context<'_>,
        ) -> EncodingResult<()> {
            writer.encode_child("String", &self.to_string(), ctx)
        }
    }

    impl XmlDecodable for Guid {
        fn decode(
            reader: &mut opcua_xml::encoding::reader::XmlStreamReader<&mut dyn Read>,
            ctx: &crate::Context<'_>,
        ) -> EncodingResult<Self> {
            let val: Option<String> = reader.decode_single_child("String", ctx)?;
            let Some(val) = val else {
                return Ok(Guid::default());
            };
            Guid::from_str(&val).map_err(Error::decoding)
        }
    }
}

impl fmt::Display for Guid {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "{}", self.uuid)
    }
}

impl fmt::Debug for Guid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.uuid.hyphenated())
    }
}

impl BinaryEncodable for Guid {
    fn byte_len(&self, _ctx: &crate::Context<'_>) -> usize {
        16
    }

    fn encode<S: Write + ?Sized>(
        &self,
        stream: &mut S,
        _ctx: &crate::Context<'_>,
    ) -> EncodingResult<()> {
        // Part 6 encodes Data1, Data2 and Data3 as little-endian integers;
        // the final eight bytes retain their UUID order.
        process_encode_io_result(stream.write_all(&self.uuid.to_bytes_le()))
    }
}

impl BinaryDecodable for Guid {
    fn decode<S: Read + ?Sized>(stream: &mut S, _ctx: &crate::Context<'_>) -> EncodingResult<Self> {
        let mut bytes = [0u8; 16];
        process_decode_io_result(stream.read_exact(&mut bytes))?;
        Ok(Guid {
            uuid: Uuid::from_bytes_le(bytes),
        })
    }
}

impl FromStr for Guid {
    type Err = <Uuid as FromStr>::Err;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Uuid::from_str(s).map(|uuid| Guid { uuid })
    }
}

impl From<Uuid> for Guid {
    fn from(uuid: Uuid) -> Self {
        Self { uuid }
    }
}

impl Default for Guid {
    fn default() -> Self {
        Self { uuid: Uuid::nil() }
    }
}

impl Guid {
    /// Creates a random Guid
    pub fn new() -> Guid {
        Guid {
            uuid: Uuid::new_v4(),
        }
    }
}

impl From<[u8; 16]> for Guid {
    /// Construct a value from canonical RFC UUID bytes, independently of UA wire order.
    fn from(bytes: [u8; 16]) -> Self {
        Self {
            uuid: Uuid::from_bytes(bytes),
        }
    }
}
impl From<Guid> for [u8; 16] {
    /// Return canonical RFC UUID bytes; binary encoding remains explicitly per-field LE.
    fn from(value: Guid) -> Self {
        *value.uuid.as_bytes()
    }
}
impl TryFrom<&[u8]> for Guid {
    type Error = uuid::Error;
    fn try_from(bytes: &[u8]) -> Result<Self, Self::Error> {
        Uuid::from_slice(bytes).map(Self::from)
    }
}
impl AsRef<[u8; 16]> for Guid {
    fn as_ref(&self) -> &[u8; 16] {
        self.uuid.as_bytes()
    }
}

#[cfg(test)]
mod contracts {
    use super::Guid;
    use crate::{
        node_id::id_ref::NodeIdRef, BinaryDecodable, BinaryEncodable, ByteString, ContextOwned,
        NodeId,
    };
    use std::{
        collections::hash_map::DefaultHasher,
        error::Error,
        hash::{Hash, Hasher},
        io::Cursor,
        str::FromStr,
    };
    const TEXT: &str = "72962b91-fa75-4ae6-8d28-b404dc7daf63";
    const CANONICAL: [u8; 16] = [
        0x72, 0x96, 0x2b, 0x91, 0xfa, 0x75, 0x4a, 0xe6, 0x8d, 0x28, 0xb4, 0x04, 0xdc, 0x7d, 0xaf,
        0x63,
    ];
    const WIRE: [u8; 16] = [
        0x91, 0x2b, 0x96, 0x72, 0x75, 0xfa, 0xe6, 0x4a, 0x8d, 0x28, 0xb4, 0x04, 0xdc, 0x7d, 0xaf,
        0x63,
    ];
    fn hash<T: Hash>(value: &T) -> u64 {
        let mut state = DefaultHasher::new();
        value.hash(&mut state);
        state.finish()
    }
    #[test]
    fn canonical_uuid_bytes_and_ua_binary_casts_are_distinct() -> Result<(), Box<dyn Error>> {
        let guid = Guid::from_str(TEXT)?;
        let bytes: [u8; 16] = guid.into();
        assert_eq!(bytes, CANONICAL);
        assert_eq!(guid.as_ref(), &CANONICAL);
        assert_eq!(Guid::from(CANONICAL), guid);
        assert_eq!(Guid::try_from(CANONICAL.as_slice())?, guid);
        let cast = ByteString::from(guid);
        assert_eq!(cast.as_ref(), &WIRE);
        assert_eq!(
            Guid::try_from(&cast).map_err(|_| "valid wire cast failed")?,
            guid
        );
        let context = ContextOwned::new_default(
            crate::namespaces::NamespaceMap::try_default().expect("test namespace root admission"),
            crate::DecodingOptions::default(),
        );
        let mut encoded = Vec::new();
        guid.encode(&mut encoded, &context.context())?;
        assert_eq!(encoded, WIRE);
        assert_eq!(
            Guid::decode(&mut Cursor::new(WIRE), &context.context())?,
            guid
        );
        assert_eq!(guid.to_string(), TEXT);
        Ok(())
    }
    #[test]
    fn identifier_borrow_hash_and_kind_match_owned_without_raw_guid_refs(
    ) -> Result<(), Box<dyn Error>> {
        let guid = Guid::from(CANONICAL);
        let node = NodeId::new(2, guid);
        let borrowed = NodeIdRef::from((2, guid));
        assert_eq!(borrowed, node);
        assert_eq!(hash(&borrowed), hash(&node));
        assert!(node == (2, guid));
        let opaque = NodeId::new(2, ByteString::from(CANONICAL.to_vec()));
        let raw = NodeIdRef::from((2, CANONICAL.as_slice()));
        assert_eq!(raw, opaque);
        assert_eq!(hash(&raw), hash(&opaque));
        assert_ne!(node, opaque);
        assert_ne!(raw, node);
        assert_ne!(borrowed, opaque);
        let context = ContextOwned::new_default(
            crate::namespaces::NamespaceMap::try_default().expect("test namespace root admission"),
            crate::DecodingOptions::default(),
        );
        let mut wire = Vec::new();
        node.encode(&mut wire, &context.context())?;
        let mut expected = vec![0x04, 2, 0];
        expected.extend_from_slice(&WIRE);
        assert_eq!(wire, expected);
        Ok(())
    }
    #[test]
    fn invalid_canonical_and_wire_lengths_reject_without_a_default_value() {
        for length in [0, 1, 15, 17, 32] {
            let bytes = vec![0u8; length];
            assert!(Guid::try_from(bytes.as_slice()).is_err());
            assert!(Guid::try_from(&ByteString::from(bytes)).is_err());
        }
        assert!(Guid::try_from(&ByteString::null()).is_err());
        assert_eq!(<[u8; 16]>::from(Guid::default()), [0; 16]);
    }
}
