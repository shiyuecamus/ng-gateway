// OPCUA for Rust
// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2017-2024 Adam Lock

//! Contains the implementation of `ExtensionObject`.

/// Typed projections retain the same admitted concrete body allocation.
pub mod body;

use std::{
    any::{Any, TypeId},
    fmt,
    io::{Read, Write},
};

use crate::{
    admission::{shared::SharedDecoded, DecodeScope, Decoded},
    write_i32, write_u8, Error, ExpandedMessageInfo, ExpandedNodeId, StatusCode, UaNullable,
};

use super::{
    encoding::{BinaryDecodable, BinaryEncodable, EncodingResult},
    node_id::NodeId,
    ObjectId,
};

#[derive(Debug)]
/// Error returned when working with extension objects.
pub struct ExtensionObjectError;

impl fmt::Display for ExtensionObjectError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ExtensionObjectError")
    }
}

/// Trait for an OPC-UA struct that can be dynamically encoded back to binary (or JSON).
/// ExtensionObject wraps a dynamic object for this trait.
/// Note that this trait is automatically implemented for anything that implements
/// [BinaryEncodable], [JsonEncodable] (with the `json` feature), [Send], [Sync],
/// [ExpandedMessageInfo], [std::fmt::Debug] and [PartialEq].
///
/// All of these are automatically derived during codegen, if you
/// want to manually implement a type that can be stored as an extension object,
/// you need to implement or derive all of these traits.
pub trait DynEncodable: Any + Send + Sync + std::fmt::Debug {
    /// Encode the struct using OPC-UA binary encoding.
    fn encode_binary(
        &self,
        stream: &mut dyn std::io::Write,
        ctx: &crate::Context<'_>,
    ) -> EncodingResult<()>;

    #[cfg(feature = "json")]
    /// Encode the struct using reversible OPC-UA JSON encoding.
    fn encode_json(
        &self,
        stream: &mut crate::json::JsonStreamWriter<&mut dyn std::io::Write>,
        ctx: &crate::Context<'_>,
    ) -> EncodingResult<()>;

    #[cfg(feature = "xml")]
    /// Encode the struct using OPC-UA XML encoding.
    fn encode_xml(
        &self,
        stream: &mut opcua_xml::encoding::writer::XmlStreamWriter<&mut dyn std::io::Write>,
        ctx: &crate::Context<'_>,
    ) -> EncodingResult<()>;

    #[cfg(feature = "xml")]
    /// The XML tag name for this struct.
    fn xml_tag_name(&self) -> &str;

    /// Get the binary byte length of this struct.
    fn byte_len_dyn(&self, ctx: &crate::Context<'_>) -> usize;

    /// Get the binary encoding ID of this struct.
    fn binary_type_id(&self) -> ExpandedNodeId;

    #[cfg(feature = "json")]
    /// Get the JSON encoding ID of this struct.
    fn json_type_id(&self) -> ExpandedNodeId;

    #[cfg(feature = "xml")]
    /// Get the XML encoding ID of this struct.
    fn xml_type_id(&self) -> ExpandedNodeId;

    /// Get the data type ID of this struct.
    fn data_type_id(&self) -> ExpandedNodeId;

    /// Compare this with dynamic object. Invokes the PartialEq implementation of self and other,
    /// if other has type `Self`.
    fn dyn_eq(&self, other: &dyn DynEncodable) -> bool;

    /// Get the type name of the type, by calling `std::any::type_name` on `Self`.
    /// Very useful for debugging.
    fn type_name(&self) -> &'static str;

    /// Override the extension object encoding used for this type.
    /// This only makes sense if the type can only ever be encoded using a single
    /// built-in encoding.
    fn override_encoding(&self) -> Option<crate::encoding::BuiltInDataEncoding>;
}

macro_rules! blanket_dyn_encodable {
    ($bound:tt $(+ $others:tt)*) => {
        impl<T> DynEncodable for T
        where
            T: $bound  $(+ $others)* + ExpandedMessageInfo + Any + std::fmt::Debug + Send + Sync + PartialEq,
        {
            fn encode_binary(&self, stream: &mut dyn std::io::Write, ctx: &crate::Context<'_>) -> EncodingResult<()> {
                BinaryEncodable::encode(self, stream, ctx)
            }

            #[cfg(feature = "json")]
            fn encode_json(
                &self,
                stream: &mut crate::json::JsonStreamWriter<&mut dyn std::io::Write>,
                ctx: &crate::Context<'_>
            ) -> EncodingResult<()> {
                JsonEncodable::encode(self, stream, ctx)
            }

            #[cfg(feature = "xml")]
            fn encode_xml(
                &self,
                stream: &mut opcua_xml::encoding::writer::XmlStreamWriter<&mut dyn std::io::Write>,
                ctx: &crate::Context<'_>,
            ) -> EncodingResult<()> {
                XmlEncodable::encode(self, stream, ctx)
            }

            #[cfg(feature = "xml")]
            fn xml_tag_name(&self,) -> &str {
                self.tag()
            }

            fn byte_len_dyn(&self, ctx: &crate::Context<'_>,) -> usize {
                BinaryEncodable::byte_len(self, ctx)
            }

            fn binary_type_id(&self) -> ExpandedNodeId {
                self.full_type_id()
            }

            #[cfg(feature = "json")]
            fn json_type_id(&self) -> ExpandedNodeId {
                self.full_json_type_id()
            }

            #[cfg(feature = "xml")]
            fn xml_type_id(&self) -> ExpandedNodeId {
                self.full_xml_type_id()
            }

            fn data_type_id(&self) -> ExpandedNodeId {
                self.full_data_type_id()
            }

            fn dyn_eq(&self, other: &dyn DynEncodable) -> bool {
                if let Some(o) = (other as &(dyn Any + Send + Sync)).downcast_ref::<Self>() {
                    o == self
                } else {
                    false
                }
            }

            fn type_name(&self) -> &'static str {
                std::any::type_name::<Self>()
            }

            fn override_encoding(&self) -> Option<crate::encoding::BuiltInDataEncoding> {
                BinaryEncodable::override_encoding(self)
            }
        }
    };
}

#[cfg(feature = "json")]
use crate::json::JsonEncodable;

#[cfg(feature = "xml")]
use crate::xml::encoding::XmlEncodable;

#[cfg(feature = "xml")]
macro_rules! blanket_call_2 {
    ($($res:tt)*) => {
        blanket_dyn_encodable!($($res)* + XmlEncodable);
    }
}
#[cfg(not(feature = "xml"))]
macro_rules! blanket_call_2 {
    ($($res:tt)*) => {
        blanket_dyn_encodable!($($res)*);
    }
}

#[cfg(feature = "json")]
macro_rules! blanket_call_1 {
    ($($res:tt)*) => {
        blanket_call_2!($($res)* + JsonEncodable);
    }
}
#[cfg(not(feature = "json"))]
macro_rules! blanket_call_1 {
    ($($res:tt)*) => {
        blanket_call_2!($($res)*);
    }
}

blanket_call_1!(BinaryEncodable);

impl PartialEq for dyn DynEncodable {
    fn eq(&self, other: &dyn DynEncodable) -> bool {
        self.dyn_eq(other)
    }
}

impl std::error::Error for ExtensionObjectError {}

impl UaNullable for ExtensionObject {}

#[cfg(feature = "json")]
mod json;

#[cfg(feature = "xml")]
mod xml;

/// An extension object holds an OPC-UA structure deserialize to a [DynEncodable].
/// This makes it possible to deserialize an extension object, the serialize it back in a different
/// format, without reflecting over or inspecting the inner type.
///
/// Note that in order for a type to be deserialized into an ExtensionObject, the
/// [crate::Context] given during deserialization needs to contain a [crate::TypeLoader]
/// that can handle the type.
#[derive(Clone)]
pub struct ExtensionObject {
    /// The allocation and its original credit remain inseparable through every observer.
    body: Option<SharedDecoded<Box<dyn DynEncodable>>>,
}

impl PartialEq for ExtensionObject {
    fn eq(&self, other: &Self) -> bool {
        match (&self.body, &other.body) {
            (Some(left), Some(right)) => left.as_ref().as_ref().dyn_eq(right.as_ref().as_ref()),
            (None, None) => true,
            _ => false,
        }
    }
}

impl fmt::Debug for ExtensionObject {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ExtensionObject")
            .field("type_name", &self.type_name())
            .finish_non_exhaustive()
    }
}

impl Default for ExtensionObject {
    fn default() -> Self {
        Self::null()
    }
}

impl BinaryEncodable for ExtensionObject {
    fn byte_len(&self, ctx: &crate::Context<'_>) -> usize {
        let type_id = self.binary_type_id();
        let id = type_id.try_resolve(ctx.namespaces());

        // Just default to null here, we'll fail later.
        let mut size = id.map(|n| n.byte_len(ctx)).unwrap_or(2usize);
        size += match &self.body {
            Some(b) => 5 + b.byte_len_dyn(ctx),
            None => 1,
        };

        size
    }

    fn encode<S: Write + ?Sized>(
        &self,
        mut stream: &mut S,
        ctx: &crate::Context<'_>,
    ) -> EncodingResult<()> {
        let body_length = self
            .body
            .as_ref()
            .map(|body| {
                i32::try_from(body.byte_len_dyn(ctx)).map_err(|_| {
                    Error::new(
                        StatusCode::BadEncodingLimitsExceeded,
                        "Extension body length exceeds its wire field",
                    )
                })
            })
            .transpose()?;
        let type_id = self.binary_type_id();
        let id = type_id.try_resolve(ctx.namespaces());
        let Some(id) = id else {
            return Err(Error::encoding(format!("Unknown encoding ID: {type_id}")));
        };

        BinaryEncodable::encode(id.as_ref(), stream, ctx)?;

        match &self.body {
            Some(b) => {
                if matches!(b.override_encoding(), Some(crate::BuiltInDataEncoding::XML)) {
                    write_u8(stream, 0x2)?;
                } else {
                    write_u8(stream, 0x1)?;
                }
                write_i32(
                    stream,
                    body_length.ok_or_else(|| Error::encoding("Missing concrete body length"))?,
                )?;
                b.encode_binary(&mut stream as &mut dyn Write, ctx)
            }
            None => write_u8(stream, 0x0),
        }
    }
}
impl BinaryDecodable for ExtensionObject {
    fn decode<S: Read + ?Sized>(
        mut stream: &mut S,
        ctx: &crate::Context<'_>,
    ) -> EncodingResult<Self> {
        let staging = ctx.allocation_scope()?;
        let context = ctx.with_decode_scope(&staging);
        let ctx = &context;
        // Extension object is depth checked to prevent deep recursion
        let _depth_lock = ctx.options().depth_lock()?;
        let node_id = NodeId::decode(stream, ctx)?;
        let encoding_type = u8::decode(stream, ctx)?;
        let body = match encoding_type {
            0x0 => None,
            0x1 => {
                let size = i32::decode(stream, ctx)?;
                if size < 0 {
                    None
                } else {
                    Some(ctx.load_from_binary(&node_id, &mut stream, Some(size as usize))?)
                }
            }
            0x2 => {
                #[cfg(feature = "xml")]
                {
                    let body = crate::UAString::decode(stream, ctx)?;
                    let Some(body) = body.value() else {
                        return Ok(ExtensionObject::null());
                    };
                    let mut cursor = std::io::Cursor::new(body.as_bytes());
                    let mut inner_stream = opcua_xml::encoding::reader::XmlStreamReader::new(
                        &mut cursor as &mut dyn Read,
                    );
                    if let Some(name) = crate::xml::enter_first_tag(&mut inner_stream, ctx)? {
                        Some(ctx.load_from_xml(&node_id, &mut inner_stream, &name)?)
                    } else {
                        None
                    }
                }

                #[cfg(not(feature = "xml"))]
                {
                    let size = i32::decode(stream, ctx)?;
                    if size < 0 {
                        None
                    } else {
                        let length = size as usize;
                        if length > ctx.options().max_byte_string_length {
                            return Err(Error::new(
                                StatusCode::BadEncodingLimitsExceeded,
                                "Opaque XML body exceeds its byte limit",
                            ));
                        }
                        Some(Self::build(ctx.allocation_scope()?, |scope| {
                            scope.reserve_array::<u8>(length)?;
                            scope.reserve_array::<u8>("XmlElement".len())?;
                            let encoding_id = node_id.try_clone(scope)?;
                            let mut bytes = Vec::new();
                            bytes.try_reserve_exact(length).map_err(|_| {
                                Error::new(StatusCode::BadOutOfMemory, "Cannot allocate opaque XML")
                            })?;
                            if bytes.capacity() != length {
                                return Err(Error::new(
                                    StatusCode::BadInternalError,
                                    "Opaque XML backing differs from admission",
                                ));
                            }
                            bytes.resize(length, 0);
                            stream.read_exact(&mut bytes)?;
                            Ok(crate::type_loader::XmlBody::new(
                                bytes,
                                encoding_id,
                                "XmlElement".to_owned(),
                            ))
                        })?)
                    }
                }
            }
            _ => {
                return Err(Error::decoding(format!(
                    "Invalid encoding type {encoding_type} in stream"
                )));
            }
        };
        Ok(body.unwrap_or_else(ExtensionObject::null))
    }
}

impl ExtensionObject {
    /// A contextual copy cannot relabel an existing dynamic owner with another byte domain.
    pub(crate) fn validate_scope(&self, scope: &DecodeScope) -> EncodingResult<()> {
        let original = scope.allocation_lease()?;
        if self
            .body
            .as_ref()
            .is_some_and(|body| !body.is_admitted_by(original.budget()))
        {
            return Err(Error::new(
                StatusCode::BadInvalidArgument,
                "Dynamic body belongs to another contextual copy domain",
            ));
        }
        Ok(())
    }

    /// Borrow the optional encoding view without exposing its Box or shared admission owner.
    pub(crate) fn body(&self) -> Option<&dyn DynEncodable> {
        self.body.as_ref().map(|body| body.as_ref().as_ref())
    }

    /// Admit a concrete Box payload before invoking the payload factory.
    /// The factory must admit variable backing in the supplied original-domain scope.
    pub fn build<T: DynEncodable>(
        scope: DecodeScope,
        build: impl FnOnce(&DecodeScope) -> EncodingResult<T>,
    ) -> EncodingResult<Self> {
        let body = SharedDecoded::build(scope, |scope| {
            scope.reserve_array::<T>(1)?;
            Ok(Box::new(build(scope)?) as Box<dyn DynEncodable>)
        })?;
        Ok(Self { body: Some(body) })
    }

    /// Decode a concrete binary body under a retained child of the caller's original scope.
    pub fn decode_binary<T: DynEncodable + BinaryDecodable>(
        stream: &mut dyn Read,
        context: &crate::Context<'_>,
    ) -> EncodingResult<Self> {
        Self::build(context.allocation_scope()?, |scope| {
            T::decode(stream, &context.with_decode_scope(scope))
        })
    }

    #[cfg(feature = "json")]
    /// Decode a concrete JSON body without resetting the caller's policy or active depth.
    pub fn decode_json<T: DynEncodable + crate::json::JsonDecodable>(
        stream: &mut crate::json::JsonStreamReader<&mut dyn Read>,
        context: &crate::Context<'_>,
    ) -> EncodingResult<Self> {
        Self::build(context.allocation_scope()?, |scope| {
            T::decode(stream, &context.with_decode_scope(scope))
        })
    }

    #[cfg(feature = "xml")]
    /// Decode a concrete XML body while retaining the original namespace and alias bindings.
    pub fn decode_xml<T: DynEncodable + crate::xml::encoding::XmlDecodable>(
        stream: &mut opcua_xml::encoding::reader::XmlStreamReader<&mut dyn Read>,
        context: &crate::Context<'_>,
    ) -> EncodingResult<Self> {
        Self::build(context.allocation_scope()?, |scope| {
            T::decode(stream, &context.with_decode_scope(scope))
        })
    }

    /// Creates a null extension object, i.e. one with no value or payload
    pub fn null() -> ExtensionObject {
        ExtensionObject { body: None }
    }

    /// Tests for an empty extension object.
    pub fn is_null(&self) -> bool {
        self.body.is_none()
    }

    /// Get the binary type ID of the inner type.
    pub fn binary_type_id(&self) -> ExpandedNodeId {
        self.body
            .as_ref()
            .map(|b| b.binary_type_id())
            .unwrap_or_else(ExpandedNodeId::null)
    }

    /// Returns the object id of the thing this extension object contains, assuming the
    /// object id can be recognised from the node id.
    pub fn object_id(&self) -> Result<ObjectId, ExtensionObjectError> {
        self.body
            .as_ref()
            .ok_or(ExtensionObjectError)?
            .binary_type_id()
            .node_id
            .as_object_id()
            .map_err(|_| ExtensionObjectError)
    }

    /// Return the inner value by reference downcast to `T`,
    /// if the inner type is present and is an instance of `T`.
    ///
    /// You can use [match_extension_object] for conveniently casting to one or more expected types.
    pub fn inner_as<T: Send + Sync + 'static>(&self) -> Option<&T> {
        self.body.as_ref().and_then(|body| {
            let value: &(dyn Any + Send + Sync) = body.as_ref().as_ref();
            value.downcast_ref()
        })
    }

    /// Get the rust [std::any::TypeId] of the inner type, if the extension object is not null.
    pub fn type_id(&self) -> Option<TypeId> {
        self.body.as_ref().map(|body| {
            let value: &(dyn Any + Send + Sync) = body.as_ref().as_ref();
            value.type_id()
        })
    }

    /// Return `true` if the inner value is an instance of `T`
    pub fn inner_is<T: 'static>(&self) -> bool {
        self.type_id() == Some(TypeId::of::<T>())
    }

    /// Get the name of the Rust type stored in the extension object, unless it is empty.
    pub fn type_name(&self) -> Option<&'static str> {
        self.body.as_ref().map(|b| b.type_name())
    }

    /// Get the full data type ID of the inner type.
    /// Note that for custom types this will not be resolved, so you need
    /// to call [`ExpandedNodeId::try_resolve`] to get the actual `NodeId`.
    pub fn data_type(&self) -> Option<ExpandedNodeId> {
        self.body.as_ref().map(|b| b.data_type_id())
    }
}

impl<T: DynEncodable> TryFrom<Decoded<T>> for ExtensionObject {
    type Error = Error;

    fn try_from(mut value: Decoded<T>) -> EncodingResult<Self> {
        value.reserve_array::<T>(1).map_err(|status| {
            Error::new(status, "Extension body Box exceeds original byte admission")
        })?;
        let body = SharedDecoded::map(value, |value| Box::new(value) as Box<dyn DynEncodable>);
        Ok(Self { body: Some(body) })
    }
}

/// Macro for inspecting an extension object by reference and taking different actions depending on the
/// inner type, like a match over types.
///
/// # Example
///
/// ```
/// use opcua_types::{ContextOwned, EUInformation, Error, match_extension_object};
/// use opcua_types::extension_object::ExtensionObject;
/// let context = ContextOwned::new_default(
///     opcua_types::namespaces::NamespaceMap::try_default()?,
///     opcua_types::DecodingOptions::default(),
/// );
/// let object = ExtensionObject::build(context.context().allocation_scope()?, |scope| {
///     scope.reserve_array::<u8>("Degrees C".len())?;
///     Ok(EUInformation { namespace_uri: "Degrees C".into(), ..Default::default() })
/// })?;
/// match_extension_object!(object,
///     value: EUInformation => assert_eq!(value.namespace_uri.as_ref(), "Degrees C"),
///     _ => panic!("unexpected fixture type"),
/// );
/// # Ok::<(), Error>(())
/// ```
#[macro_export]
macro_rules! match_extension_object {
    (_final { $($nom:tt)* }) => {
        $($nom)*
    };
    (_inner $obj:ident, { $($nom:tt)* }, _ => $t:expr $(,)?) => {
        match_extension_object!(_final {
            $($nom)*
            else {
                $t
            }
        })
    };
    (_inner $obj:ident, { $($nom:tt)* }, $tok:ident: $typ:ty => $t:expr $(,)?) => {
        match_extension_object!(_final {
            $($nom)*
            else if let Some($tok) = $obj.inner_as::<$typ>() {
                $t
            }
        })
    };
    (_inner $obj:ident, { $($nom:tt)* }, $tok:ident: $typ:ty => $t:expr, $($r:tt)*) => {
        match_extension_object!(_inner $obj, {
            $($nom)*
            else if let Some($tok) = $obj.inner_as::<$typ>() {
                $t
            }
        }, $($r)*)
    };
    ($obj:ident, $tok:ident: $typ:ty => $t:expr, $($r:tt)*) => {
        match_extension_object!(_inner $obj, {
            if let Some($tok) = $obj.inner_as::<$typ>() {
                $t
            }
        }, $($r)*)
    };
}

#[cfg(test)]
mod ownership_tests;
