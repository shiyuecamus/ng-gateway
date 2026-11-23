//! Native scalar conversion materializes output only inside the original context domain.

mod numeric;

use super::Variant;
use crate::{
    admission::{buffer::ByteBuffer, cloning::AdmittedClone, DecodeScope, Decoded},
    array::values::Ref,
    Context, DateTime, EncodingResult, Error, ExpandedNodeId, Guid, LocalizedText, NodeId,
    QualifiedName, StatusCode, UAString, VariantScalarTypeId,
};
use std::{fmt, io::Write, str::FromStr};

impl Decoded<Variant> {
    /// Perform the implicit native scalar conversion with actual output admission.
    pub fn convert_scalar(
        value: &Variant,
        target: VariantScalarTypeId,
        context: &Context<'_>,
    ) -> EncodingResult<Self> {
        scalar(value, target, context, false)
    }

    /// Perform the explicit native scalar cast, preserving resource failures as errors.
    pub fn cast_scalar(
        value: &Variant,
        target: VariantScalarTypeId,
        context: &Context<'_>,
    ) -> EncodingResult<Self> {
        scalar(value, target, context, true)
    }
}

fn scalar(
    source: &Variant,
    target: VariantScalarTypeId,
    ctx: &Context<'_>,
    explicit: bool,
) -> EncodingResult<Decoded<Variant>> {
    let Some(value) = single(Ref::from(source)) else {
        return Ok(ctx.allocation_scope()?.finish(Variant::Empty));
    };
    if kind(&value) == target {
        return Decoded::try_from((value, ctx.allocation_scope()?));
    }
    if let Some(value) = implicit(&value, target, ctx)? {
        return Ok(value);
    }
    if explicit {
        if let Some(value) = cast(&value, target, ctx)? {
            return Ok(value);
        }
    }
    Ok(ctx.allocation_scope()?.finish(Variant::Empty))
}

fn single<'a>(mut value: Ref<'a>) -> Option<Ref<'a>> {
    loop {
        match value {
            Ref::Variant(Variant::Empty) => return None,
            Ref::Variant(Variant::Array(array)) => {
                if array.len() != 1 {
                    return None;
                }
                value = array.values().get(0)?;
            }
            Ref::Variant(nested) => value = Ref::from(nested),
            value => return Some(value),
        }
    }
}

fn kind(value: &Ref<'_>) -> VariantScalarTypeId {
    match value {
        Ref::Boolean(_) => VariantScalarTypeId::Boolean,
        Ref::SByte(_) => VariantScalarTypeId::SByte,
        Ref::Byte(_) => VariantScalarTypeId::Byte,
        Ref::Int16(_) => VariantScalarTypeId::Int16,
        Ref::UInt16(_) => VariantScalarTypeId::UInt16,
        Ref::Int32(_) => VariantScalarTypeId::Int32,
        Ref::UInt32(_) => VariantScalarTypeId::UInt32,
        Ref::Int64(_) => VariantScalarTypeId::Int64,
        Ref::UInt64(_) => VariantScalarTypeId::UInt64,
        Ref::Float(_) => VariantScalarTypeId::Float,
        Ref::Double(_) => VariantScalarTypeId::Double,
        Ref::String(_) => VariantScalarTypeId::String,
        Ref::DateTime(_) => VariantScalarTypeId::DateTime,
        Ref::Guid(_) => VariantScalarTypeId::Guid,
        Ref::ByteString(_) => VariantScalarTypeId::ByteString,
        Ref::XmlElement(_) => VariantScalarTypeId::XmlElement,
        Ref::NodeId(_) => VariantScalarTypeId::NodeId,
        Ref::ExpandedNodeId(_) => VariantScalarTypeId::ExpandedNodeId,
        Ref::StatusCode(_) => VariantScalarTypeId::StatusCode,
        Ref::QualifiedName(_) => VariantScalarTypeId::QualifiedName,
        Ref::LocalizedText(_) => VariantScalarTypeId::LocalizedText,
        Ref::ExtensionObject(_) => VariantScalarTypeId::ExtensionObject,
        Ref::DataValue(_) => VariantScalarTypeId::DataValue,
        Ref::Variant(_) => VariantScalarTypeId::Variant,
        Ref::DiagnosticInfo(_) => VariantScalarTypeId::DiagnosticInfo,
    }
}

fn numeric_target(target: VariantScalarTypeId) -> bool {
    matches!(
        target,
        VariantScalarTypeId::Boolean
            | VariantScalarTypeId::SByte
            | VariantScalarTypeId::Byte
            | VariantScalarTypeId::Int16
            | VariantScalarTypeId::UInt16
            | VariantScalarTypeId::Int32
            | VariantScalarTypeId::UInt32
            | VariantScalarTypeId::Int64
            | VariantScalarTypeId::UInt64
            | VariantScalarTypeId::Float
            | VariantScalarTypeId::Double
            | VariantScalarTypeId::StatusCode
    )
}

fn fixed_string_number(value: &str, target: VariantScalarTypeId) -> Option<Variant> {
    match target {
        VariantScalarTypeId::Boolean if value.eq_ignore_ascii_case("true") || value == "1" => {
            Some(Variant::Boolean(true))
        }
        VariantScalarTypeId::Boolean if value.eq_ignore_ascii_case("false") || value == "0" => {
            Some(Variant::Boolean(false))
        }
        VariantScalarTypeId::SByte => value.parse::<i8>().ok().map(Variant::SByte),
        VariantScalarTypeId::Byte => value.parse::<u8>().ok().map(Variant::Byte),
        VariantScalarTypeId::Int16 => value.parse::<i16>().ok().map(Variant::Int16),
        VariantScalarTypeId::UInt16 => value.parse::<u16>().ok().map(Variant::UInt16),
        VariantScalarTypeId::Int32 => value.parse::<i32>().ok().map(Variant::Int32),
        VariantScalarTypeId::UInt32 => value.parse::<u32>().ok().map(Variant::UInt32),
        VariantScalarTypeId::Int64 => value.parse::<i64>().ok().map(Variant::Int64),
        VariantScalarTypeId::UInt64 => value.parse::<u64>().ok().map(Variant::UInt64),
        VariantScalarTypeId::Float => value.parse::<f32>().ok().map(Variant::Float),
        VariantScalarTypeId::Double => value.parse::<f64>().ok().map(Variant::Double),
        _ => None,
    }
}

fn formatted(value: &dyn fmt::Display, ctx: &Context<'_>) -> EncodingResult<Decoded<Variant>> {
    let scope = ctx.allocation_scope()?;
    let mut output = ByteBuffer::new(&scope, ctx.options().max_string_length)?;
    if let Err(error) = write!(&mut output, "{value}") {
        return Err(output.failure().map_or_else(
            || Error::encoding(error),
            |status| Error::new(status, "Converted text exceeds original admission"),
        ));
    }
    output
        .finish()?
        .try_map(|bytes| {
            String::from_utf8(bytes)
                .map(UAString::from)
                .map(Variant::String)
                .map_err(|_| StatusCode::BadEncodingError)
        })
        .map_err(|status| Error::new(status, "Native formatted value is not UTF-8"))
}

fn implicit(
    value: &Ref<'_>,
    target: VariantScalarTypeId,
    ctx: &Context<'_>,
) -> EncodingResult<Option<Decoded<Variant>>> {
    if numeric_target(target) {
        let converted = if let Ref::String(value) = value {
            fixed_string_number(value.as_ref(), target)
        } else {
            numeric::convert(value, target, false)
        };
        return converted
            .map(|value| ctx.allocation_scope().map(|scope| scope.finish(value)))
            .transpose();
    }
    match (value, target) {
        (Ref::NodeId(value), VariantScalarTypeId::String) => formatted(*value, ctx).map(Some),
        (Ref::ExpandedNodeId(value), VariantScalarTypeId::String) => {
            formatted(*value, ctx).map(Some)
        }
        (Ref::QualifiedName(value), VariantScalarTypeId::String) => {
            Decoded::try_from((Ref::String(&value.name), ctx.allocation_scope()?)).map(Some)
        }
        (Ref::LocalizedText(value), VariantScalarTypeId::String) => {
            Decoded::try_from((Ref::String(&value.text), ctx.allocation_scope()?)).map(Some)
        }
        (Ref::QualifiedName(value), VariantScalarTypeId::LocalizedText) => {
            let scope = ctx.allocation_scope()?;
            scope.reserve_array::<LocalizedText>(1)?;
            let value = LocalizedText {
                locale: UAString::null(),
                text: value.name.try_clone(&scope)?,
            };
            Ok(Some(scope.finish(Variant::LocalizedText(Box::new(value)))))
        }
        (Ref::NodeId(value), VariantScalarTypeId::ExpandedNodeId) => {
            let scope = ctx.allocation_scope()?;
            scope.reserve_array::<ExpandedNodeId>(1)?;
            let value = ExpandedNodeId::from(value.try_clone(&scope)?);
            Ok(Some(scope.finish(Variant::ExpandedNodeId(Box::new(value)))))
        }
        (Ref::String(value), VariantScalarTypeId::Guid) => match Guid::from_str(value.as_ref()) {
            Ok(value) => Decoded::try_from((Ref::Guid(&value), ctx.allocation_scope()?)).map(Some),
            Err(_) => Ok(None),
        },
        _ => Ok(None),
    }
}

fn parsed_node_id(value: &str, ctx: &Context<'_>) -> EncodingResult<Option<Decoded<Variant>>> {
    if value.is_empty() {
        return Ok(None);
    }
    let scope = ctx.allocation_scope()?;
    scope.reserve_array::<NodeId>(1)?;
    match NodeId::parse_scoped(value, &scope, ctx.options()) {
        Ok(value) => Ok(Some(scope.finish(Variant::NodeId(Box::new(value))))),
        Err(error) if resource(error.status()) => Err(error),
        Err(_) => Ok(None),
    }
}

fn resource(status: StatusCode) -> bool {
    matches!(
        status,
        StatusCode::BadEncodingLimitsExceeded
            | StatusCode::BadOutOfMemory
            | StatusCode::BadInternalError
            | StatusCode::BadInvalidArgument
    )
}

fn cast(
    value: &Ref<'_>,
    target: VariantScalarTypeId,
    ctx: &Context<'_>,
) -> EncodingResult<Option<Decoded<Variant>>> {
    if numeric_target(target) {
        return numeric::convert(value, target, true)
            .map(|value| ctx.allocation_scope().map(|scope| scope.finish(value)))
            .transpose();
    }
    match (value, target) {
        (Ref::Boolean(value), VariantScalarTypeId::String) => formatted(*value, ctx).map(Some),
        (Ref::SByte(value), VariantScalarTypeId::String) => formatted(*value, ctx).map(Some),
        (Ref::Byte(value), VariantScalarTypeId::String) => formatted(*value, ctx).map(Some),
        (Ref::Int16(value), VariantScalarTypeId::String) => formatted(*value, ctx).map(Some),
        (Ref::UInt16(value), VariantScalarTypeId::String) => formatted(*value, ctx).map(Some),
        (Ref::Int32(value), VariantScalarTypeId::String) => formatted(*value, ctx).map(Some),
        (Ref::UInt32(value), VariantScalarTypeId::String) => formatted(*value, ctx).map(Some),
        (Ref::Int64(value), VariantScalarTypeId::String) => formatted(*value, ctx).map(Some),
        (Ref::UInt64(value), VariantScalarTypeId::String) => formatted(*value, ctx).map(Some),
        (Ref::Float(value), VariantScalarTypeId::String) => formatted(*value, ctx).map(Some),
        (Ref::Double(value), VariantScalarTypeId::String) => formatted(*value, ctx).map(Some),
        (Ref::DateTime(value), VariantScalarTypeId::String) => formatted(*value, ctx).map(Some),
        (Ref::Guid(value), VariantScalarTypeId::String) => formatted(*value, ctx).map(Some),
        (Ref::ByteString(value), VariantScalarTypeId::Guid) => match Guid::try_from(*value) {
            Ok(value) => Decoded::try_from((Ref::Guid(&value), ctx.allocation_scope()?)).map(Some),
            Err(_) => Ok(None),
        },
        (Ref::Guid(value), VariantScalarTypeId::ByteString) => {
            if ctx.options().max_byte_string_length < 16 {
                return Err(Error::new(
                    StatusCode::BadEncodingLimitsExceeded,
                    "Guid bytes exceed byte-string limit",
                ));
            }
            let scope = ctx.allocation_scope()?;
            scope.reserve_array::<u8>(16)?;
            let bytes = crate::ByteString::from(**value);
            Ok(Some(scope.finish(Variant::ByteString(bytes))))
        }
        (Ref::ExpandedNodeId(value), VariantScalarTypeId::NodeId) => {
            if value.server_index != 0 {
                return Ok(None);
            }
            let namespace = if value.namespace_uri.is_empty() {
                value.node_id.namespace
            } else if let Some(index) = ctx.namespaces().get_index(value.namespace_uri.as_ref()) {
                index
            } else {
                return Ok(None);
            };
            let scope = ctx.allocation_scope()?;
            scope.reserve_array::<NodeId>(1)?;
            let mut value = value.node_id.try_clone(&scope)?;
            value.namespace = namespace;
            Ok(Some(scope.finish(Variant::NodeId(Box::new(value)))))
        }
        (Ref::String(value), VariantScalarTypeId::NodeId) => parsed_node_id(value.as_ref(), ctx),
        (Ref::String(value), VariantScalarTypeId::DateTime) => {
            match DateTime::from_str(value.as_ref()) {
                Ok(value) => {
                    Decoded::try_from((Ref::DateTime(&value), ctx.allocation_scope()?)).map(Some)
                }
                Err(_) => Ok(None),
            }
        }
        (Ref::String(value), VariantScalarTypeId::LocalizedText) => {
            let scope = ctx.allocation_scope()?;
            scope.reserve_array::<LocalizedText>(1)?;
            let value = LocalizedText {
                locale: UAString::null(),
                text: value.try_clone(&scope)?,
            };
            Ok(Some(scope.finish(Variant::LocalizedText(Box::new(value)))))
        }
        (Ref::String(value), VariantScalarTypeId::QualifiedName) => {
            let scope = ctx.allocation_scope()?;
            scope.reserve_array::<QualifiedName>(1)?;
            let value = QualifiedName {
                namespace_index: 0,
                name: value.try_clone(&scope)?,
            };
            Ok(Some(scope.finish(Variant::QualifiedName(Box::new(value)))))
        }
        (Ref::String(value), VariantScalarTypeId::ExpandedNodeId) => {
            if value.is_empty() {
                return Ok(None);
            }
            let scope = ctx.allocation_scope()?;
            scope.reserve_array::<ExpandedNodeId>(1)?;
            match parse_expanded(value.as_ref(), ctx, &scope) {
                Ok(value) => Ok(Some(scope.finish(Variant::ExpandedNodeId(Box::new(value))))),
                Err(error) if resource(error.status()) => Err(error),
                Err(_) => Ok(None),
            }
        }
        _ => Ok(None),
    }
}

fn parse_expanded(
    mut value: &str,
    ctx: &Context<'_>,
    scope: &DecodeScope,
) -> EncodingResult<ExpandedNodeId> {
    let invalid = || {
        Error::new(
            StatusCode::BadNodeIdInvalid,
            "Invalid expanded identifier lexical form",
        )
    };
    if value.len() > ctx.options().max_string_length {
        return Err(Error::new(
            StatusCode::BadEncodingLimitsExceeded,
            "Expanded identifier exceeds lexical limit",
        ));
    }
    let server_index = if let Some(rest) = value.strip_prefix("svr=") {
        let (index, rest) = rest.split_once(';').ok_or_else(invalid)?;
        if index.is_empty() || !index.bytes().all(|byte| byte.is_ascii_digit()) {
            return Err(invalid());
        }
        value = rest;
        index.parse::<u32>().map_err(|_| invalid())?
    } else {
        0
    };
    let (namespace, namespace_uri) = if let Some(rest) = value.strip_prefix("nsu=") {
        let (uri, rest) = rest.split_once(';').ok_or_else(invalid)?;
        if uri.is_empty() {
            return Err(invalid());
        }
        value = rest;
        (0, decoded_uri(uri, ctx, scope)?)
    } else if let Some(rest) = value.strip_prefix("ns=") {
        let (index, rest) = rest.split_once(';').ok_or_else(invalid)?;
        if index.is_empty() || !index.bytes().all(|byte| byte.is_ascii_digit()) {
            return Err(invalid());
        }
        value = rest;
        (
            index.parse::<u16>().map_err(|_| invalid())?,
            UAString::null(),
        )
    } else {
        (0, UAString::null())
    };
    let mut node_id = NodeId::parse_scoped(value, scope, ctx.options())?;
    node_id.namespace = namespace;
    Ok(ExpandedNodeId {
        node_id,
        namespace_uri,
        server_index,
    })
}

fn decoded_uri(value: &str, ctx: &Context<'_>, scope: &DecodeScope) -> EncodingResult<UAString> {
    let invalid = || {
        Error::new(
            StatusCode::BadNodeIdInvalid,
            "Invalid expanded identifier URI encoding",
        )
    };
    let mut input = value.as_bytes();
    let mut length = 0usize;
    while !input.is_empty() {
        input = if input[0] == b'%' {
            if !input.get(1).is_some_and(u8::is_ascii_hexdigit)
                || !input.get(2).is_some_and(u8::is_ascii_hexdigit)
            {
                return Err(invalid());
            }
            &input[3..]
        } else {
            &input[1..]
        };
        length = length.checked_add(1).ok_or_else(|| {
            Error::new(
                StatusCode::BadEncodingLimitsExceeded,
                "Expanded URI length overflow",
            )
        })?;
    }
    if length > ctx.options().max_string_length {
        return Err(Error::new(
            StatusCode::BadEncodingLimitsExceeded,
            "Expanded URI exceeds string limit",
        ));
    }
    scope.reserve_array::<u8>(length)?;
    let mut bytes = Vec::new();
    bytes.try_reserve_exact(length).map_err(|_| {
        Error::new(
            StatusCode::BadOutOfMemory,
            "Cannot allocate admitted expanded URI",
        )
    })?;
    if bytes.capacity() != length {
        return Err(Error::new(
            StatusCode::BadInternalError,
            "Expanded URI backing differs from admission",
        ));
    }
    let mut input = value.as_bytes();
    while !input.is_empty() {
        if input[0] == b'%' {
            let (Some(high), Some(low)) = (
                input.get(1).and_then(|byte| (*byte as char).to_digit(16)),
                input.get(2).and_then(|byte| (*byte as char).to_digit(16)),
            ) else {
                return Err(invalid());
            };
            bytes.push((high * 16 + low) as u8);
            input = &input[3..];
        } else {
            bytes.push(input[0]);
            input = &input[1..];
        }
    }
    let text = String::from_utf8(bytes).map_err(|_| invalid())?;
    if text.chars().any(char::is_control) {
        return Err(invalid());
    }
    Ok(UAString::from(text))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ContextOwned;
    use ng_gateway_runtime::admission::ByteLease;
    use std::mem::size_of;

    #[test]
    fn scalar_conversion_refusal_retains_source_and_recovers_original_domain() -> EncodingResult<()>
    {
        let owner = ContextOwned::new_default(
            crate::namespaces::NamespaceMap::try_default().expect("test namespace root admission"),
            crate::DecodingOptions::default(),
        );
        let budget = owner.allocation_budget();
        let baseline = budget.used_bytes();
        let source = Variant::from("s=owned");
        let bytes = size_of::<NodeId>() + "owned".len();
        let mut pressure = ByteLease::new(budget.clone());
        assert!(pressure.grow(budget.limit() - baseline - bytes));
        let result = Decoded::<Variant>::cast_scalar(
            &source,
            VariantScalarTypeId::NodeId,
            &owner.context(),
        )?;
        assert_eq!(result.as_ref(), &Variant::from(NodeId::new(0, "owned")));
        assert!(
            matches!(Decoded::<Variant>::cast_scalar(&source, VariantScalarTypeId::NodeId, &owner.context()), Err(error) if error.status() == StatusCode::BadEncodingLimitsExceeded)
        );
        assert_eq!(source, Variant::from("s=owned"));
        drop(result);
        drop(pressure);
        assert_eq!(budget.used_bytes(), baseline);
        drop(Decoded::<Variant>::cast_scalar(
            &source,
            VariantScalarTypeId::NodeId,
            &owner.context(),
        )?);
        assert_eq!(budget.used_bytes(), baseline);
        Ok(())
    }

    #[test]
    fn scalar_conversion_uses_native_values_without_numeric_source_boxes() -> EncodingResult<()> {
        let owner = ContextOwned::new_default(
            crate::namespaces::NamespaceMap::try_default().expect("test namespace root admission"),
            crate::DecodingOptions::default(),
        );
        let budget = owner.allocation_budget();
        let baseline = budget.used_bytes();
        let mut pressure = ByteLease::new(budget.clone());
        assert!(pressure.grow(budget.limit() - baseline));
        let value = Variant::from(vec![42u32]);
        let result = Decoded::<Variant>::convert_scalar(
            &value,
            VariantScalarTypeId::Int64,
            &owner.context(),
        )?;
        assert_eq!(result.as_ref(), &Variant::Int64(42));
        let result = Decoded::<Variant>::convert_scalar(
            &Variant::from("TRUE"),
            VariantScalarTypeId::Boolean,
            &owner.context(),
        )?;
        assert_eq!(result.as_ref(), &Variant::Boolean(true));
        assert_eq!(budget.used_bytes(), budget.limit());
        drop(pressure);
        assert_eq!(budget.used_bytes(), baseline);
        Ok(())
    }

    #[test]
    fn string_to_node_id_requires_the_explicit_cast_rule() -> EncodingResult<()> {
        let owner = ContextOwned::new_default(
            crate::namespaces::NamespaceMap::try_default().expect("test namespace root admission"),
            crate::DecodingOptions::default(),
        );
        let value = Variant::from("s=item");
        let implicit = Decoded::<Variant>::convert_scalar(
            &value,
            VariantScalarTypeId::NodeId,
            &owner.context(),
        )?;
        assert_eq!(implicit.as_ref(), &Variant::Empty);
        let explicit =
            Decoded::<Variant>::cast_scalar(&value, VariantScalarTypeId::NodeId, &owner.context())?;
        assert_eq!(explicit.as_ref(), &Variant::from(NodeId::new(0, "item")));
        Ok(())
    }

    #[test]
    fn scalar_conversion_binds_expanded_namespace_and_preserves_remote_identity(
    ) -> EncodingResult<()> {
        let mut owner = ContextOwned::new_default(
            crate::namespaces::NamespaceMap::try_default().expect("test namespace root admission"),
            crate::DecodingOptions::default(),
        );
        let mut namespaces = owner.namespaces().clone();
        let index = namespaces.add_namespace("urn:known;水")?;
        owner.set_namespaces(namespaces)?;
        let budget = owner.allocation_budget();
        let baseline = budget.used_bytes();
        let source = Variant::from(ExpandedNodeId {
            node_id: NodeId::new(99, "item"),
            namespace_uri: "urn:known;水".into(),
            server_index: 0,
        });
        let result = Decoded::<Variant>::cast_scalar(
            &source,
            VariantScalarTypeId::NodeId,
            &owner.context(),
        )?;
        assert_eq!(result.as_ref(), &Variant::from(NodeId::new(index, "item")));
        drop(result);
        for (uri, server) in [("urn:missing", 0), ("urn:known;水", 2)] {
            let source = Variant::from(ExpandedNodeId {
                node_id: NodeId::new(99, "item"),
                namespace_uri: uri.into(),
                server_index: server,
            });
            let result = Decoded::<Variant>::cast_scalar(
                &source,
                VariantScalarTypeId::NodeId,
                &owner.context(),
            )?;
            assert_eq!(result.as_ref(), &Variant::Empty);
        }
        assert_eq!(budget.used_bytes(), baseline);
        Ok(())
    }

    #[test]
    fn scalar_conversion_retains_expanded_lexical_allocations_and_retires_failures(
    ) -> EncodingResult<()> {
        let owner = ContextOwned::new_default(
            crate::namespaces::NamespaceMap::try_default().expect("test namespace root admission"),
            crate::DecodingOptions::default(),
        );
        let budget = owner.allocation_budget();
        let baseline = budget.used_bytes();
        let source = Variant::from("svr=3;nsu=urn:known%3Bzone;s=item");
        let result = Decoded::<Variant>::cast_scalar(
            &source,
            VariantScalarTypeId::ExpandedNodeId,
            &owner.context(),
        )?;
        let Variant::ExpandedNodeId(value) = result.as_ref() else {
            return Err(Error::new(
                StatusCode::BadInternalError,
                "Missing admitted expanded identifier",
            ));
        };
        assert_eq!(value.namespace_uri.as_ref(), "urn:known;zone");
        assert_eq!(value.server_index, 3);
        assert_eq!(value.node_id, NodeId::new(0, "item"));
        drop(result);
        for lexical in ["svr=no;ns=1;i=42", "nsu=bad%gg;s=item", "nsu=bad%FF;s=item"] {
            let result = Decoded::<Variant>::cast_scalar(
                &Variant::from(lexical),
                VariantScalarTypeId::ExpandedNodeId,
                &owner.context(),
            )?;
            assert_eq!(result.as_ref(), &Variant::Empty);
            assert_eq!(budget.used_bytes(), baseline);
        }
        Ok(())
    }

    #[test]
    fn scalar_numeric_conversion_rejects_wrap_and_float_boundary_saturation() -> EncodingResult<()>
    {
        let owner = ContextOwned::new_default(
            crate::namespaces::NamespaceMap::try_default().expect("test namespace root admission"),
            crate::DecodingOptions::default(),
        );
        let cases = [
            (Variant::UInt16(u16::MAX), VariantScalarTypeId::Int16),
            (Variant::UInt32(u32::MAX), VariantScalarTypeId::Int32),
            (Variant::UInt64(u64::MAX), VariantScalarTypeId::Int64),
            (Variant::Int16(-1), VariantScalarTypeId::UInt32),
            (
                Variant::Double(9_223_372_036_854_775_808.0),
                VariantScalarTypeId::Int64,
            ),
            (
                Variant::Double(18_446_744_073_709_551_616.0),
                VariantScalarTypeId::UInt64,
            ),
            (Variant::Double(-0.1), VariantScalarTypeId::Byte),
            (Variant::Double(f64::NAN), VariantScalarTypeId::Int64),
            (Variant::Double(f64::INFINITY), VariantScalarTypeId::Int64),
        ];
        for (source, target) in cases {
            let result = Decoded::<Variant>::cast_scalar(&source, target, &owner.context())?;
            assert_eq!(
                result.as_ref(),
                &Variant::Empty,
                "source={source:?}, target={target:?}"
            );
        }
        for (source, expected) in [
            (Variant::Double(12.5), 13),
            (Variant::Double(-12.5), -12),
            (Variant::Float(8_388_609.0), 8_388_609),
        ] {
            let result = Decoded::<Variant>::cast_scalar(
                &source,
                VariantScalarTypeId::Int32,
                &owner.context(),
            )?;
            assert_eq!(result.as_ref(), &Variant::Int32(expected));
        }
        Ok(())
    }

    #[test]
    fn scalar_numeric_conversion_observes_explicit_status_and_nonzero_boolean_rules(
    ) -> EncodingResult<()> {
        let owner = ContextOwned::new_default(
            crate::namespaces::NamespaceMap::try_default().expect("test namespace root admission"),
            crate::DecodingOptions::default(),
        );
        let status = Variant::StatusCode(StatusCode::BadUnexpectedError);
        let implicit = Decoded::<Variant>::convert_scalar(
            &status,
            VariantScalarTypeId::UInt32,
            &owner.context(),
        )?;
        assert_eq!(implicit.as_ref(), &Variant::Empty);
        let explicit = Decoded::<Variant>::cast_scalar(
            &status,
            VariantScalarTypeId::UInt32,
            &owner.context(),
        )?;
        assert_eq!(
            explicit.as_ref(),
            &Variant::UInt32(StatusCode::BadUnexpectedError.bits())
        );
        let status = Decoded::<Variant>::convert_scalar(
            &Variant::UInt16(0x8001),
            VariantScalarTypeId::StatusCode,
            &owner.context(),
        )?;
        assert_eq!(
            status.as_ref(),
            &Variant::StatusCode(StatusCode::from(0x8001_0000))
        );
        for (source, expected) in [
            (Variant::Byte(2), true),
            (Variant::Int64(-99), true),
            (Variant::Double(0.5), true),
            (Variant::UInt64(0), false),
            (Variant::Float(-0.0), false),
        ] {
            let result = Decoded::<Variant>::cast_scalar(
                &source,
                VariantScalarTypeId::Boolean,
                &owner.context(),
            )?;
            assert_eq!(result.as_ref(), &Variant::Boolean(expected));
        }
        let implicit = Decoded::<Variant>::convert_scalar(
            &Variant::UInt32(42),
            VariantScalarTypeId::Int32,
            &owner.context(),
        )?;
        assert_eq!(implicit.as_ref(), &Variant::Empty);
        let explicit = Decoded::<Variant>::cast_scalar(
            &Variant::UInt32(42),
            VariantScalarTypeId::Int32,
            &owner.context(),
        )?;
        assert_eq!(explicit.as_ref(), &Variant::Int32(42));
        Ok(())
    }
}
