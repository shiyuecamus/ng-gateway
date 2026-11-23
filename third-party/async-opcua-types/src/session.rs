//! Secret session credential ownership with the unchanged NodeId wire representation.

use crate::{
    admission::{shared::SharedDecoded, DecodeScope, Decoded},
    BinaryDecodable, BinaryEncodable, ByteString, Context, EncodingResult, Identifier, NodeId,
    StatusCode, UaNullable,
};
use ng_gateway_runtime::admission::ByteBudget;
use std::{
    fmt,
    io::{Read, Write},
};

/// A Session nonce has distinct limits from a SecureChannel policy nonce (Part4 5.7).
/// Its bounded inline bytes require no independent heap owner or shared identifier allocation.
#[derive(Clone, PartialEq, Eq)]
pub struct SessionNonce {
    bytes: [u8; Self::MAX_LENGTH],
    length: u8,
}

impl SessionNonce {
    /// OPC UA Part4 Session nonce minimum length, in octets.
    pub const MIN_LENGTH: usize = 32;
    /// OPC UA Part4 Session nonce maximum length, in octets.
    pub const MAX_LENGTH: usize = 128;

    /// Validate the protocol length before asking the caller's vetted generator to fill bytes.
    pub fn generate(length: usize, fill: impl FnOnce(&mut [u8])) -> Result<Self, StatusCode> {
        if !(Self::MIN_LENGTH..=Self::MAX_LENGTH).contains(&length) {
            return Err(StatusCode::BadNonceInvalid);
        }
        let mut value = Self {
            bytes: [0; Self::MAX_LENGTH],
            length: length as u8,
        };
        fill(&mut value.bytes[..length]);
        Ok(value)
    }
}

impl TryFrom<&ByteString> for SessionNonce {
    type Error = StatusCode;
    fn try_from(value: &ByteString) -> Result<Self, Self::Error> {
        let bytes = value.as_ref();
        if !(Self::MIN_LENGTH..=Self::MAX_LENGTH).contains(&bytes.len()) {
            return Err(StatusCode::BadNonceInvalid);
        }
        let mut nonce = Self {
            bytes: [0; Self::MAX_LENGTH],
            length: bytes.len() as u8,
        };
        nonce.bytes[..bytes.len()].copy_from_slice(bytes);
        Ok(nonce)
    }
}

impl AsRef<[u8]> for SessionNonce {
    fn as_ref(&self) -> &[u8] {
        &self.bytes[..usize::from(self.length)]
    }
}

impl fmt::Debug for SessionNonce {
    fn fmt(&self, output: &mut fmt::Formatter<'_>) -> fmt::Result {
        output.debug_struct("SessionNonce").finish_non_exhaustive()
    }
}

/// A secret session credential. Clone retains the original variable backing and byte credit.
#[derive(Clone)]
pub struct SessionAuthenticationToken {
    value: TokenValue,
}

#[derive(Clone)]
enum TokenValue {
    Inline(NodeId),
    Shared(SharedDecoded<NodeId>),
}

impl SessionAuthenticationToken {
    /// Admit a variable credential copy before allocating its native backing and owner.
    pub fn new(value: &NodeId, budget: &ByteBudget) -> Result<Self, StatusCode> {
        if matches!(
            value.identifier,
            Identifier::Numeric(_) | Identifier::Guid(_)
        ) {
            return Ok(Self {
                value: TokenValue::Inline(value.clone()),
            });
        }
        let value = SharedDecoded::build(DecodeScope::new(budget), |scope| value.try_clone(scope))
            .map_err(|error| error.status())?;
        Ok(Self {
            value: TokenValue::Shared(value),
        })
    }

    /// A credential cannot silently retain variable bytes outside its runtime's aggregate domain.
    pub fn is_admitted_by(&self, budget: &ByteBudget) -> bool {
        match &self.value {
            TokenValue::Inline(_) => true,
            TokenValue::Shared(value) => value.is_admitted_by(budget),
        }
    }

    fn from_decoded(
        value: NodeId,
        ctx: &Context<'_>,
        backing_admitted: bool,
    ) -> EncodingResult<Self> {
        if matches!(
            value.identifier,
            Identifier::Numeric(_) | Identifier::Guid(_)
        ) {
            return Ok(Self {
                value: TokenValue::Inline(value),
            });
        }
        let owned = if let Some(scope) = ctx.options().allocation {
            if !backing_admitted {
                scope.reserve_array::<u8>(value.heap_bytes())?;
            }
            let backing = value.heap_bytes();
            scope.finish_part(value, backing)?
        } else {
            // Offline decoding retains the original Context domain too.
            let scope = ctx.allocation_scope()?;
            scope.reserve_array::<u8>(value.heap_bytes())?;
            scope.finish(value)
        };
        Ok(Self {
            value: TokenValue::Shared(SharedDecoded::from(owned)),
        })
    }
}

impl From<Decoded<NodeId>> for SessionAuthenticationToken {
    fn from(value: Decoded<NodeId>) -> Self {
        if matches!(
            value.identifier,
            Identifier::Numeric(_) | Identifier::Guid(_)
        ) {
            return Self {
                value: TokenValue::Inline(value.as_ref().clone()),
            };
        }
        Self {
            value: TokenValue::Shared(SharedDecoded::from(value)),
        }
    }
}

impl Default for SessionAuthenticationToken {
    fn default() -> Self {
        Self {
            value: TokenValue::Inline(NodeId::null()),
        }
    }
}

impl From<u32> for SessionAuthenticationToken {
    fn from(value: u32) -> Self {
        Self {
            value: TokenValue::Inline(NodeId::new(0, value)),
        }
    }
}

impl AsRef<NodeId> for SessionAuthenticationToken {
    fn as_ref(&self) -> &NodeId {
        match &self.value {
            TokenValue::Inline(value) => value,
            TokenValue::Shared(value) => value.as_ref(),
        }
    }
}

impl fmt::Debug for SessionAuthenticationToken {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SessionAuthenticationToken")
            .finish_non_exhaustive()
    }
}
impl PartialEq for SessionAuthenticationToken {
    fn eq(&self, other: &Self) -> bool {
        self.as_ref() == other.as_ref()
    }
}
impl Eq for SessionAuthenticationToken {}
impl UaNullable for SessionAuthenticationToken {
    fn is_ua_null(&self) -> bool {
        self.as_ref().is_null()
    }
}
impl BinaryEncodable for SessionAuthenticationToken {
    fn byte_len(&self, ctx: &Context<'_>) -> usize {
        self.as_ref().byte_len(ctx)
    }
    fn encode<S: Write + ?Sized>(&self, stream: &mut S, ctx: &Context<'_>) -> EncodingResult<()> {
        self.as_ref().encode(stream, ctx)
    }
}
impl BinaryDecodable for SessionAuthenticationToken {
    fn decode<S: Read + ?Sized>(stream: &mut S, ctx: &Context<'_>) -> EncodingResult<Self> {
        let value = NodeId::decode(stream, ctx)?;
        Self::from_decoded(value, ctx, true)
    }
}

#[cfg(feature = "json")]
mod json {
    use super::*;
    use crate::json::{JsonDecodable, JsonEncodable};
    use struson::{reader::JsonStreamReader, writer::JsonStreamWriter};
    impl JsonEncodable for SessionAuthenticationToken {
        fn encode(
            &self,
            writer: &mut JsonStreamWriter<&mut dyn Write>,
            ctx: &Context<'_>,
        ) -> EncodingResult<()> {
            JsonEncodable::encode(self.as_ref(), writer, ctx)
        }
    }
    impl JsonDecodable for SessionAuthenticationToken {
        fn decode(
            reader: &mut JsonStreamReader<&mut dyn Read>,
            ctx: &Context<'_>,
        ) -> EncodingResult<Self> {
            Self::from_decoded(<NodeId as JsonDecodable>::decode(reader, ctx)?, ctx, false)
        }
    }
}

#[cfg(feature = "xml")]
mod xml {
    use super::*;
    use {
        crate::xml::encoding::XmlDecodable, crate::xml::encoding::XmlEncodable,
        crate::xml::encoding::XmlType, crate::Error,
    };
    impl XmlType for SessionAuthenticationToken {
        const TAG: &'static str = <NodeId as XmlType>::TAG;
    }
    impl XmlEncodable for SessionAuthenticationToken {
        fn encode(
            &self,
            writer: &mut opcua_xml::encoding::writer::XmlStreamWriter<&mut dyn Write>,
            ctx: &Context<'_>,
        ) -> Result<(), Error> {
            XmlEncodable::encode(self.as_ref(), writer, ctx)
        }
    }
    impl XmlDecodable for SessionAuthenticationToken {
        fn decode(
            reader: &mut opcua_xml::encoding::reader::XmlStreamReader<&mut dyn Read>,
            ctx: &Context<'_>,
        ) -> Result<Self, Error> {
            Self::from_decoded(<NodeId as XmlDecodable>::decode(reader, ctx)?, ctx, false)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ByteString, ContextOwned, RequestHeader};
    use std::io::Cursor;

    fn values() -> Result<Vec<NodeId>, Box<dyn std::error::Error>> {
        Ok(vec![
            NodeId::null(),
            NodeId::new(0, 42u32),
            "g=01234567-89ab-cdef-0123-456789abcdef".parse()?,
            NodeId::new(0, "秘密-token"),
            NodeId::new(0, ByteString::from(vec![0x5a; 128])),
        ])
    }

    #[test]
    fn credential_wire_is_exact_node_id_and_clones_retain_only_one_variable_owner(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let context = ContextOwned::new_default(
            crate::namespaces::NamespaceMap::try_default().expect("test namespace root admission"),
            crate::DecodingOptions::default(),
        );
        let base = context.context();
        for value in values()? {
            let budget = {
                let root = ByteBudget::control_bytes().expect("test root layout");
                ByteBudget::try_new(root.checked_add(65536).expect("test quota total"))
                    .expect("test budget admission")
            };
            let token = SessionAuthenticationToken::new(&value, &budget)?;
            let mut wire = Vec::new();
            let mut expected = Vec::new();
            BinaryEncodable::encode(&token, &mut wire, &base)?;
            BinaryEncodable::encode(&value, &mut expected, &base)?;
            assert_eq!(wire, expected);
            assert_eq!(token.byte_len(&base), value.byte_len(&base));
            let bytes = budget.used_bytes();
            let header = RequestHeader::new(token.clone(), &crate::DateTime::null(), 7);
            let copied = header.clone();
            assert_eq!(budget.used_bytes(), bytes);
            assert_eq!(header.authentication_token.as_ref(), &value);
            assert!(!format!("{header:?}").contains("秘密-token"));
            drop(token);
            drop(header);
            assert_eq!(budget.used_bytes(), bytes);
            drop(copied);
            assert_eq!(
                budget.used_bytes(),
                ByteBudget::control_bytes().expect("root layout")
            );
        }
        Ok(())
    }

    #[test]
    fn decoded_variable_credential_transfers_credit_out_of_root_and_recovers_exact_quota(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let value = NodeId::new(0, ByteString::from(vec![0xa5; 512]));
        let context = ContextOwned::new_default(
            crate::namespaces::NamespaceMap::try_default().expect("test namespace root admission"),
            crate::DecodingOptions::default(),
        );
        let base = context.context();
        let mut wire = Vec::new();
        BinaryEncodable::encode(&value, &mut wire, &base)?;
        let bytes = 512;
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(bytes).expect("test quota total"))
                .expect("test budget admission")
        };
        let scope = DecodeScope::new(&budget);
        let scoped = base.with_decode_scope(&scope);
        let value = <SessionAuthenticationToken as BinaryDecodable>::decode(
            &mut Cursor::new(&wire),
            &scoped,
        )?;
        let root = scope.finish(value);
        let retained = root.as_ref().clone();
        drop(root);
        assert_eq!(
            budget.used_bytes(),
            bytes + ByteBudget::control_bytes().expect("root layout")
        );
        assert!(retained.is_admitted_by(&budget));
        let scope = DecodeScope::new(&budget);
        let scoped = base.with_decode_scope(&scope);
        assert!(
            matches!(<SessionAuthenticationToken as BinaryDecodable>::decode(&mut Cursor::new(&wire), &scoped),
            Err(error) if error.status() == StatusCode::BadEncodingLimitsExceeded)
        );
        assert_eq!(
            budget.used_bytes(),
            bytes + ByteBudget::control_bytes().expect("root layout")
        );
        drop(retained);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        let recovered = <SessionAuthenticationToken as BinaryDecodable>::decode(
            &mut Cursor::new(&wire),
            &scoped,
        )?;
        assert_eq!(
            budget.used_bytes(),
            bytes + ByteBudget::control_bytes().expect("root layout")
        );
        drop(recovered);
        drop(scope);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }

    #[test]
    fn admitted_variable_credential_conversion_moves_backing_and_retains_final_credit(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let bytes = 512;
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(bytes).expect("test quota total"))
                .expect("test budget admission")
        };
        let scope = DecodeScope::new(&budget);
        let mut backing = scope.vector::<u8>(512)?;
        backing.resize(512, 0xa5);
        let pointer = backing.as_ptr();
        let token = SessionAuthenticationToken::from(
            scope.finish(NodeId::new(0, ByteString::from(backing))),
        );
        match &token.as_ref().identifier {
            Identifier::ByteString(value) => assert_eq!(value.as_ref().as_ptr(), pointer),
            _ => panic!("generated credential representation changed"),
        }
        assert_eq!(
            budget.used_bytes(),
            bytes + ByteBudget::control_bytes().expect("root layout")
        );
        let observer = token.clone();
        drop(token);
        assert_eq!(
            budget.used_bytes(),
            bytes + ByteBudget::control_bytes().expect("root layout")
        );
        assert!(SessionAuthenticationToken::new(observer.as_ref(), &budget).is_err());
        drop(observer);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        let short = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(512).expect("test quota total"))
                .expect("test budget admission")
        };
        let scope = DecodeScope::new(&short);
        let mut backing = scope.vector::<u8>(512)?;
        backing.resize(512, 0xa5);
        let retained = SessionAuthenticationToken::from(
            scope.finish(NodeId::new(0, ByteString::from(backing))),
        );
        assert_eq!(short.used_bytes(), short.limit());
        assert!(retained.is_admitted_by(&short));
        drop(retained);
        assert_eq!(
            short.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }

    #[test]
    fn variable_credential_refuses_zero_quota_and_remembers_its_original_domain(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let value = NodeId::new(0, "secret");
        let zero = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(0).expect("test quota total"))
                .expect("test budget admission")
        };
        assert!(matches!(
            SessionAuthenticationToken::new(&value, &zero),
            Err(StatusCode::BadEncodingLimitsExceeded)
        ));
        assert_eq!(
            zero.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        let left = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(65536).expect("test quota total"))
                .expect("test budget admission")
        };
        let right = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(65536).expect("test quota total"))
                .expect("test budget admission")
        };
        let token = SessionAuthenticationToken::new(&value, &left)?;
        assert!(token.is_admitted_by(&left));
        assert!(!token.is_admitted_by(&right));
        assert_eq!(
            right.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        drop(token);
        assert_eq!(
            left.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }

    #[cfg(feature = "json")]
    #[test]
    fn credential_json_encoding_preserves_node_id_schema_and_decoded_owner(
    ) -> Result<(), Box<dyn std::error::Error>> {
        use crate::json::{JsonDecodable, JsonEncodable};
        use struson::{
            reader::JsonStreamReader,
            writer::{JsonStreamWriter, JsonWriter},
        };
        let context = ContextOwned::new_default(
            crate::namespaces::NamespaceMap::try_default().expect("test namespace root admission"),
            crate::DecodingOptions::default(),
        );
        for value in values()? {
            let budget = {
                let root = ByteBudget::control_bytes().expect("test root layout");
                ByteBudget::try_new(root.checked_add(65536).expect("test quota total"))
                    .expect("test budget admission")
            };
            let scope = DecodeScope::new(&budget);
            let base = context.context();
            let scoped = base.with_decode_scope(&scope);
            let token = SessionAuthenticationToken::new(&value, &budget)?;
            let mut encoded = Vec::new();
            let mut expected = Vec::new();
            {
                let mut writer = JsonStreamWriter::new(&mut encoded as &mut dyn Write);
                JsonEncodable::encode(&token, &mut writer, &scoped)?;
                writer.finish_document()?;
                let mut writer = JsonStreamWriter::new(&mut expected as &mut dyn Write);
                JsonEncodable::encode(&value, &mut writer, &scoped)?;
                writer.finish_document()?;
            }
            assert_eq!(encoded, expected);
            let mut input = encoded.as_slice();
            let mut reader = JsonStreamReader::new(&mut input as &mut dyn Read);
            let decoded =
                <SessionAuthenticationToken as JsonDecodable>::decode(&mut reader, &scoped)?;
            assert_eq!(decoded, token);
            assert!(decoded.is_admitted_by(&budget));
            drop(decoded);
            drop(token);
            drop(scope);
            assert_eq!(
                budget.used_bytes(),
                ByteBudget::control_bytes().expect("root layout")
            );
        }
        Ok(())
    }

    #[cfg(feature = "xml")]
    #[test]
    fn credential_xml_encoding_preserves_node_id_schema_and_decoded_owner(
    ) -> Result<(), Box<dyn std::error::Error>> {
        use crate::xml::encoding::XmlEncodable;
        let context = ContextOwned::new_default(
            crate::namespaces::NamespaceMap::try_default().expect("test namespace root admission"),
            crate::DecodingOptions::default(),
        );
        for value in values()? {
            let budget = {
                let root = ByteBudget::control_bytes().expect("test root layout");
                ByteBudget::try_new(root.checked_add(65536).expect("test quota total"))
                    .expect("test budget admission")
            };
            let scope = DecodeScope::new(&budget);
            let base = context.context();
            let scoped = base.with_decode_scope(&scope);
            let token = SessionAuthenticationToken::new(&value, &budget)?;
            let mut encoded = Vec::new();
            let mut expected = Vec::new();
            XmlEncodable::encode(
                &token,
                &mut opcua_xml::encoding::writer::XmlStreamWriter::new(
                    &mut encoded as &mut dyn Write,
                ),
                &scoped,
            )?;
            XmlEncodable::encode(
                &value,
                &mut opcua_xml::encoding::writer::XmlStreamWriter::new(
                    &mut expected as &mut dyn Write,
                ),
                &scoped,
            )?;
            assert_eq!(encoded, expected);
            let decoded =
                crate::fixtures::decode_xml_body::<SessionAuthenticationToken>(&encoded, &scoped)?;
            assert_eq!(decoded, token);
            assert!(decoded.is_admitted_by(&budget));
            drop(decoded);
            drop(token);
            drop(scope);
            assert_eq!(
                budget.used_bytes(),
                ByteBudget::control_bytes().expect("root layout")
            );
        }
        Ok(())
    }
}
