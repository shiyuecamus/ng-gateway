//! Native element factories cannot run before their complete array layout is admitted.

use super::{admission::DecodeScope, BinaryDecodable, EncodingResult};
use crate::{
    admission::{cloning::AdmittedClone, Decoded},
    extension_object::{body::ExtensionBody, ExtensionObject},
    session::SessionAuthenticationToken,
    DataValue, Range, Variant,
};
use crate::{ByteString, Context, ContextOwned, NodeId, StatusCode, UAString};
use ng_gateway_runtime::admission::ByteBudget;
use std::{
    alloc::Layout,
    future::{pending, Future},
    io::{Cursor, Read},
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    task::{Context as TaskContext, Poll, Waker},
};

static ELEMENT_DECODES: AtomicUsize = AtomicUsize::new(0);

/// A nonzero native value whose decoder records actual invocation.
struct ProbeElement {
    /// Real inline payload occupies the admitted native vector slots.
    _payload: [u8; 128],
}

impl BinaryDecodable for ProbeElement {
    fn decode<S: Read + ?Sized>(stream: &mut S, ctx: &Context<'_>) -> EncodingResult<Self> {
        ELEMENT_DECODES.fetch_add(1, Ordering::SeqCst);
        let _ = u8::decode(stream, ctx)?;
        Ok(Self { _payload: [0; 128] })
    }
}

#[test]
fn native_decoded_bytes_denial_precedes_element_factory() -> Result<(), Box<dyn std::error::Error>>
{
    let root165 = ByteBudget::control_bytes().expect("test root layout");
    let domain = ByteBudget::try_new(root165.checked_add(0).expect("test quota total"))
        .expect("test budget admission");
    let scope = DecodeScope::new(&domain);
    let mut context = ContextOwned::new_default(
        crate::namespaces::NamespaceMap::try_default().expect("test namespace root admission"),
        crate::DecodingOptions::default(),
    );
    context.options_mut().client_offset = chrono::Duration::seconds(1);
    let base = context.context();
    let ctx = base.with_decode_scope(&scope);
    let cloned = Context::from(&ctx);
    let zero_offset = ctx.with_zero_offset();
    for current in [&ctx, &cloned, &zero_offset] {
        ELEMENT_DECODES.store(0, Ordering::SeqCst);
        let mut wire = Cursor::new([2u8, 0, 0, 0, 17, 23]);
        let result = Option::<Vec<ProbeElement>>::decode(&mut wire, current);
        assert!(
            matches!(&result, Err(error) if error.status() == StatusCode::BadEncodingLimitsExceeded),
            "native array DTO was constructed without decoded byte admission"
        );
        assert_eq!(ELEMENT_DECODES.load(Ordering::SeqCst), 0);
    }
    assert_eq!(domain.used_bytes(), root165);
    Ok(())
}

#[test]
fn native_decoded_array_owner_survives_typed_handoff_and_recovers_exact_quota(
) -> Result<(), Box<dyn std::error::Error>> {
    let bytes = Layout::array::<u32>(2)?.size();
    let root166 = ByteBudget::control_bytes().expect("test root layout");
    let domain = ByteBudget::try_new(root166.checked_add(bytes).expect("test quota total"))
        .expect("test budget admission");
    let scope = DecodeScope::new(&domain);
    let context = ContextOwned::new_default(
        crate::namespaces::NamespaceMap::try_default().expect("test namespace root admission"),
        crate::DecodingOptions::default(),
    );
    let base = context.context();
    let ctx = base.with_decode_scope(&scope);
    let wire = [2u8, 0, 0, 0, 5, 0, 0, 0, 9, 0, 0, 0];
    let value = Option::<Vec<u32>>::decode(&mut Cursor::new(wire), &ctx)?;
    let owner = scope.finish(value);
    assert_eq!(domain.used_bytes(), bytes + root166);
    assert_eq!(owner.as_ref().as_deref(), Some(&[5, 9][..]));
    let owner = owner.map(Option::unwrap_or_default);
    assert_eq!(owner.as_ref().as_slice(), &[5, 9]);
    let next_scope = DecodeScope::new(&domain);
    let next_ctx = base.with_decode_scope(&next_scope);
    let refused = Option::<Vec<u32>>::decode(&mut Cursor::new(wire), &next_ctx);
    assert!(
        matches!(refused, Err(error) if error.status() == StatusCode::BadEncodingLimitsExceeded)
    );
    assert_eq!(domain.used_bytes(), bytes + root166);
    drop(owner);
    assert_eq!(domain.used_bytes(), root166);
    let recovered = Option::<Vec<u32>>::decode(&mut Cursor::new(wire), &next_ctx)?;
    let recovered = next_scope.finish(recovered);
    assert_eq!(domain.used_bytes(), bytes + root166);
    drop(recovered);
    assert_eq!(domain.used_bytes(), root166);
    Ok(())
}

/// A string length bound is independent of the aggregate decoded byte domain.
#[test]
fn native_variable_string_denial_precedes_body_allocation() -> Result<(), Box<dyn std::error::Error>>
{
    let root167 = ByteBudget::control_bytes().expect("test root layout");
    let domain = ByteBudget::try_new(root167.checked_add(0).expect("test quota total"))
        .expect("test budget admission");
    let scope = DecodeScope::new(&domain);
    let context = ContextOwned::new_default(
        crate::namespaces::NamespaceMap::try_default().expect("test namespace root admission"),
        crate::DecodingOptions::default(),
    );
    let base = context.context();
    let ctx = base.with_decode_scope(&scope);
    let result = <UAString as BinaryDecodable>::decode(
        &mut Cursor::new([4u8, 0, 0, 0, b'd', b'a', b't', b'a']),
        &ctx,
    );
    assert!(
        matches!(result, Err(error) if error.status() == StatusCode::BadEncodingLimitsExceeded),
        "native String body bypassed its original aggregate byte admission"
    );
    assert_eq!(domain.used_bytes(), root167);
    Ok(())
}

/// ByteString payloads retain their original octets under the same aggregate policy.
#[test]
fn native_variable_bytestring_denial_precedes_body_allocation(
) -> Result<(), Box<dyn std::error::Error>> {
    let root168 = ByteBudget::control_bytes().expect("test root layout");
    let domain = ByteBudget::try_new(root168.checked_add(0).expect("test quota total"))
        .expect("test budget admission");
    let scope = DecodeScope::new(&domain);
    let context = ContextOwned::new_default(
        crate::namespaces::NamespaceMap::try_default().expect("test namespace root admission"),
        crate::DecodingOptions::default(),
    );
    let base = context.context();
    let ctx = base.with_decode_scope(&scope);
    let result = <ByteString as BinaryDecodable>::decode(
        &mut Cursor::new([4u8, 0, 0, 0, 0, 127, 128, 255]),
        &ctx,
    );
    assert!(
        matches!(result, Err(error) if error.status() == StatusCode::BadEncodingLimitsExceeded),
        "native ByteString body bypassed its original aggregate byte admission"
    );
    assert_eq!(domain.used_bytes(), root168);
    Ok(())
}

#[test]
fn native_variable_null_empty_utf8_and_octets_keep_exact_owned_bytes(
) -> Result<(), Box<dyn std::error::Error>> {
    for (wire, expected_null) in [(&[255u8, 255, 255, 255][..], true), (&[0u8; 4][..], false)] {
        let root169 = ByteBudget::control_bytes().expect("test root layout");
        let domain = ByteBudget::try_new(root169.checked_add(0).expect("test quota total"))
            .expect("test budget admission");
        let scope = DecodeScope::new(&domain);
        let context = ContextOwned::new_default(
            crate::namespaces::NamespaceMap::try_default().expect("test namespace root admission"),
            crate::DecodingOptions::default(),
        );
        let base = context.context();
        let ctx = base.with_decode_scope(&scope);
        let text = <UAString as BinaryDecodable>::decode(&mut Cursor::new(wire), &ctx)?;
        let bytes = <ByteString as BinaryDecodable>::decode(&mut Cursor::new(wire), &ctx)?;
        assert_eq!(text.is_null(), expected_null);
        assert_eq!(bytes.is_null(), expected_null);
        assert_eq!(domain.used_bytes(), root169);
    }
    let root170 = ByteBudget::control_bytes().expect("test root layout");
    let domain = ByteBudget::try_new(root170.checked_add(5).expect("test quota total"))
        .expect("test budget admission");
    let scope = DecodeScope::new(&domain);
    let context = ContextOwned::new_default(
        crate::namespaces::NamespaceMap::try_default().expect("test namespace root admission"),
        crate::DecodingOptions::default(),
    );
    let base = context.context();
    let ctx = base.with_decode_scope(&scope);
    let text = <UAString as BinaryDecodable>::decode(
        &mut Cursor::new([5u8, 0, 0, 0, b'm', 195, 184, b'd', b'e']),
        &ctx,
    )?;
    let owner = scope.finish(text);
    assert_eq!(owner.as_ref().as_ref(), "m\u{f8}de");
    assert_eq!(domain.used_bytes(), 5 + root170);
    drop(owner);
    assert_eq!(domain.used_bytes(), root170);
    let scope = DecodeScope::new(&domain);
    let ctx = base.with_decode_scope(&scope);
    let bytes = <ByteString as BinaryDecodable>::decode(
        &mut Cursor::new([5u8, 0, 0, 0, 0, 127, 128, 254, 255]),
        &ctx,
    )?;
    let owner = scope.finish(bytes);
    assert_eq!(owner.as_ref().as_ref(), &[0u8, 127, 128, 254, 255]);
    assert_eq!(domain.used_bytes(), 5 + root170);
    drop(owner);
    assert_eq!(domain.used_bytes(), root170);
    Ok(())
}

#[test]
fn native_variable_nested_strings_share_array_and_body_admission(
) -> Result<(), Box<dyn std::error::Error>> {
    let header = Layout::array::<UAString>(2)?.size();
    let root171 = ByteBudget::control_bytes().expect("test root layout");
    let domain = ByteBudget::try_new(root171.checked_add(header + 5).expect("test quota total"))
        .expect("test budget admission");
    let scope = DecodeScope::new(&domain);
    let context = ContextOwned::new_default(
        crate::namespaces::NamespaceMap::try_default().expect("test namespace root admission"),
        crate::DecodingOptions::default(),
    );
    let base = context.context();
    let ctx = base.with_decode_scope(&scope);
    let wire = [
        2u8, 0, 0, 0, 3, 0, 0, 0, b'a', b'b', b'c', 2, 0, 0, 0, b'd', b'e',
    ];
    let value = Option::<Vec<UAString>>::decode(&mut Cursor::new(wire), &ctx)?;
    let owner = scope.finish(value).map(Option::unwrap_or_default);
    assert_eq!(domain.used_bytes(), header + 5 + root171);
    assert_eq!(owner.as_ref()[0].as_ref(), "abc");
    assert_eq!(owner.as_ref()[1].as_ref(), "de");
    drop(owner);
    assert_eq!(domain.used_bytes(), root171);
    Ok(())
}

#[test]
fn native_variable_invalid_lengths_utf8_and_truncation_return_all_scope_credit(
) -> Result<(), Box<dyn std::error::Error>> {
    let cases = [
        &[254u8, 255, 255, 255][..],
        &[1u8, 0, 0, 0, 128][..],
        &[4u8, 0, 0, 0, b'a'][..],
    ];
    for wire in cases {
        let root172 = ByteBudget::control_bytes().expect("test root layout");
        let domain = ByteBudget::try_new(root172.checked_add(16).expect("test quota total"))
            .expect("test budget admission");
        let scope = DecodeScope::new(&domain);
        let context = ContextOwned::new_default(
            crate::namespaces::NamespaceMap::try_default().expect("test namespace root admission"),
            crate::DecodingOptions::default(),
        );
        let base = context.context();
        let ctx = base.with_decode_scope(&scope);
        let result = <UAString as BinaryDecodable>::decode(&mut Cursor::new(wire), &ctx);
        assert!(matches!(result, Err(error) if error.status() == StatusCode::BadDecodingError));
        drop(scope);
        assert_eq!(domain.used_bytes(), root172);
    }
    let root173 = ByteBudget::control_bytes().expect("test root layout");
    let domain = ByteBudget::try_new(root173.checked_add(3).expect("test quota total"))
        .expect("test budget admission");
    let scope = DecodeScope::new(&domain);
    let context = ContextOwned::new_default(
        crate::namespaces::NamespaceMap::try_default().expect("test namespace root admission"),
        crate::DecodingOptions::default(),
    );
    let base = context.context();
    let ctx = base.with_decode_scope(&scope);
    let mut wire = Cursor::new([4u8, 0, 0, 0, 0, 127, 128, 255]);
    let result = <ByteString as BinaryDecodable>::decode(&mut wire, &ctx);
    assert!(
        matches!(result, Err(error) if error.status() == StatusCode::BadEncodingLimitsExceeded)
    );
    assert_eq!(wire.position(), 4);
    assert_eq!(domain.used_bytes(), root173);
    Ok(())
}

#[test]
fn native_extension_known_box_admission_precedes_fixed_field_decode(
) -> Result<(), Box<dyn std::error::Error>> {
    let root174 = ByteBudget::control_bytes().expect("test root layout");
    let domain = ByteBudget::try_new(root174.checked_add(0).expect("test quota total"))
        .expect("test budget admission");
    let scope = DecodeScope::new(&domain);
    let context = ContextOwned::new_default(
        crate::namespaces::NamespaceMap::try_default().expect("test namespace root admission"),
        crate::DecodingOptions::default(),
    );
    let base = context.context();
    let ctx = base.with_decode_scope(&scope);
    let mut wire = Cursor::new([0u8; 16]);
    let result =
        crate::extension_object::ExtensionObject::decode_binary::<crate::Range>(&mut wire, &ctx);
    assert!(
        matches!(result, Err(error) if error.status() == StatusCode::BadEncodingLimitsExceeded),
        "known ExtensionObject box bypassed native allocation admission"
    );
    assert_eq!(wire.position(), 0);
    assert_eq!(domain.used_bytes(), root174);
    Ok(())
}

#[test]
fn native_extension_fallback_admission_precedes_raw_body_decode(
) -> Result<(), Box<dyn std::error::Error>> {
    let root175 = ByteBudget::control_bytes().expect("test root layout");
    let domain = ByteBudget::try_new(root175.checked_add(0).expect("test quota total"))
        .expect("test budget admission");
    let scope = DecodeScope::new(&domain);
    let context = ContextOwned::new_default(
        crate::namespaces::NamespaceMap::try_default().expect("test namespace root admission"),
        crate::DecodingOptions::default(),
    );
    let base = context.context();
    let ctx = base.with_decode_scope(&scope);
    let mut wire = Cursor::new([0u8, 127, 128, 255]);
    let result = ctx.load_from_binary(&crate::NodeId::new(2, 70000u32), &mut wire, Some(4));
    assert!(
        matches!(result, Err(error) if error.status() == StatusCode::BadEncodingLimitsExceeded),
        "fallback ExtensionObject payload bypassed native allocation admission"
    );
    assert_eq!(wire.position(), 0);
    assert_eq!(domain.used_bytes(), root175);
    Ok(())
}

#[test]
fn native_extension_known_decoder_cannot_cross_its_declared_body(
) -> Result<(), Box<dyn std::error::Error>> {
    let context = ContextOwned::new_default(
        crate::namespaces::NamespaceMap::try_default().expect("test namespace root admission"),
        crate::DecodingOptions::default(),
    );
    let ctx = context.context();
    let mut wire = Cursor::new([0u8; 20]);
    let node = crate::NodeId::from(crate::ObjectId::RangeEncodingDefaultBinary);
    let result = ctx.load_from_binary(&node, &mut wire, Some(8));
    assert!(
        matches!(result, Err(error) if error.status() == StatusCode::BadDecodingError),
        "known ExtensionObject decoder consumed beyond its declared body length"
    );
    assert!(wire.position() <= 8);
    Ok(())
}

#[test]
fn native_extension_empty_opaque_body_keeps_type_identity() -> Result<(), Box<dyn std::error::Error>>
{
    let node = crate::NodeId::new(2, 70000u32);
    let context = ContextOwned::new_default(
        crate::namespaces::NamespaceMap::try_default().expect("test namespace root admission"),
        crate::DecodingOptions::default(),
    );
    let ctx = context.context();
    let value = crate::fixtures::body(
        &crate::ByteStringBody::new(ByteString::from(Vec::<u8>::new()), node.clone()),
        &ctx,
    );
    let mut wire = Vec::new();
    crate::BinaryEncodable::encode(&value, &mut wire, &ctx)?;
    let decoded = <crate::extension_object::ExtensionObject as BinaryDecodable>::decode(
        &mut Cursor::new(wire),
        &ctx,
    )?;
    assert!(
        !decoded.is_null(),
        "empty opaque ExtensionObject was collapsed into null and lost its encoding identity"
    );
    let body = decoded
        .inner_as::<crate::ByteStringBody>()
        .ok_or("missing empty opaque body")?;
    assert_eq!(body.encoding_id(), &node);
    assert!(!body.raw_body().is_null());
    assert!(body.raw_body().as_ref().is_empty());
    Ok(())
}

#[test]
fn native_extension_known_box_retains_exact_quota_and_preserves_following_field(
) -> Result<(), Box<dyn std::error::Error>> {
    let bytes = crate::fixtures::body_storage::<crate::Range>();
    let root176 = ByteBudget::control_bytes().expect("test root layout");
    let budget = ByteBudget::try_new(root176.checked_add(bytes).expect("test quota total"))
        .expect("test budget admission");
    let scope = DecodeScope::new(&budget);
    let context = ContextOwned::new_default(
        crate::namespaces::NamespaceMap::try_default().expect("test namespace root admission"),
        crate::DecodingOptions::default(),
    );
    let base = context.context();
    let ctx = base.with_decode_scope(&scope);
    let mut encoded = Vec::new();
    encoded.extend_from_slice(&1.25f64.to_le_bytes());
    encoded.extend_from_slice(&9.5f64.to_le_bytes());
    encoded.extend_from_slice(&[17, 23, 42, 99]);
    let mut wire = Cursor::new(encoded);
    let node = crate::NodeId::from(crate::ObjectId::RangeEncodingDefaultBinary);
    let value = ctx.load_from_binary(&node, &mut wire, Some(16))?;
    assert_eq!(wire.position(), 16);
    drop(scope);
    let owner = value;
    assert_eq!(budget.used_bytes(), bytes + root176);
    let range = owner
        .inner_as::<crate::Range>()
        .ok_or("missing decoded Range")?;
    assert_eq!((range.low, range.high), (1.25, 9.5));
    drop(owner);
    assert_eq!(budget.used_bytes(), root176);
    Ok(())
}

#[test]
fn native_extension_opaque_clone_and_payload_share_one_exact_scope(
) -> Result<(), Box<dyn std::error::Error>> {
    for node in [
        crate::NodeId::new(2, 70000u32),
        crate::NodeId::new(2, "opaque-identity"),
    ] {
        let identity = match &node.identifier {
            crate::Identifier::String(value) => value.as_ref().len(),
            _ => 0,
        };
        let bytes = crate::fixtures::body_storage::<crate::ByteStringBody>() + 4 + identity;
        let root177 = ByteBudget::control_bytes().expect("test root layout");
        let budget = ByteBudget::try_new(root177.checked_add(bytes).expect("test quota total"))
            .expect("test budget admission");
        let scope = DecodeScope::new(&budget);
        let context = ContextOwned::new_default(
            crate::namespaces::NamespaceMap::try_default().expect("test namespace root admission"),
            crate::DecodingOptions::default(),
        );
        let base = context.context();
        let ctx = base.with_decode_scope(&scope);
        let mut wire = Cursor::new([0u8, 127, 128, 255, 42]);
        let value = ctx.load_from_binary(&node, &mut wire, Some(4))?;
        assert_eq!(wire.position(), 4);
        drop(scope);
        let owner = value;
        assert_eq!(budget.used_bytes(), bytes + root177);
        let raw = owner
            .inner_as::<crate::ByteStringBody>()
            .ok_or("missing opaque body")?;
        assert_eq!(raw.encoding_id(), &node);
        assert_eq!(raw.raw_body().as_ref(), &[0u8, 127, 128, 255]);
        let address = raw.raw_body().as_ref().as_ptr();
        let observer = owner.clone();
        drop(owner);
        assert_eq!(budget.used_bytes(), bytes + root177);
        assert_eq!(
            observer
                .inner_as::<crate::ByteStringBody>()
                .ok_or("missing shared opaque body")?
                .raw_body()
                .as_ref()
                .as_ptr(),
            address
        );
        drop(observer);
        assert_eq!(budget.used_bytes(), root177);
    }
    Ok(())
}

#[test]
fn native_extension_declared_body_rejects_short_trailing_and_opaque_limit(
) -> Result<(), Box<dyn std::error::Error>> {
    let context = ContextOwned::new_default(
        crate::namespaces::NamespaceMap::try_default().expect("test namespace root admission"),
        crate::DecodingOptions::default(),
    );
    let ctx = context.context();
    let node = crate::NodeId::from(crate::ObjectId::RangeEncodingDefaultBinary);
    for length in [0, 8, 20] {
        let mut wire = Cursor::new([0u8; 24]);
        let result = ctx.load_from_binary(&node, &mut wire, Some(length));
        assert!(matches!(result, Err(error) if error.status() == StatusCode::BadDecodingError));
        assert!(wire.position() <= length as u64);
    }
    let mut context = ContextOwned::new_default(
        crate::namespaces::NamespaceMap::try_default().expect("test namespace root admission"),
        crate::DecodingOptions::default(),
    );
    context.options_mut().max_byte_string_length = 3;
    let ctx = context.context();
    let mut wire = Cursor::new([0u8; 4]);
    let result = ctx.load_from_binary(&crate::NodeId::new(2, 70000u32), &mut wire, Some(4));
    assert!(matches!(result, Err(error) if error.status() == StatusCode::BadDecodingError));
    assert_eq!(wire.position(), 0);
    Ok(())
}

#[test]
fn native_typed_values_all_wire_kinds_require_slot_admission(
) -> Result<(), Box<dyn std::error::Error>> {
    let mut bypassed = Vec::new();
    for kind in 1u8..=25 {
        let root178 = ByteBudget::control_bytes().expect("test root layout");
        let budget = ByteBudget::try_new(root178.checked_add(0).expect("test quota total"))
            .expect("test budget admission");
        let scope = DecodeScope::new(&budget);
        let context = ContextOwned::new_default(
            crate::namespaces::NamespaceMap::try_default().expect("test namespace root admission"),
            crate::DecodingOptions::default(),
        );
        let base = context.context();
        let ctx = base.with_decode_scope(&scope);
        let mut encoded = vec![kind | 0x80, 1, 0, 0, 0];
        encoded.extend_from_slice(&[0u8; 64]);
        let mut wire = Cursor::new(encoded);
        let result = <crate::Variant as BinaryDecodable>::decode(&mut wire, &ctx);
        if !matches!(result, Err(error) if error.status() == StatusCode::BadEncodingLimitsExceeded)
            || wire.position() != 5
        {
            bypassed.push(kind);
        }
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
    }
    assert!(
        bypassed.is_empty(),
        "native typed Values slots bypassed aggregate byte admission: {bypassed:?}"
    );
    Ok(())
}

#[test]
fn native_typed_values_all_wire_kinds_fit_observed_exact_storage_and_recover(
) -> Result<(), Box<dyn std::error::Error>> {
    for kind in 1u8..=25 {
        let context = ContextOwned::new_default(
            crate::namespaces::NamespaceMap::try_default().expect("test namespace root admission"),
            crate::DecodingOptions::default(),
        );
        let base = context.context();
        let mut encoded = vec![kind | 0x80, 1, 0, 0, 0];
        encoded.extend_from_slice(&[0u8; 64]);
        let reference =
            <crate::Variant as BinaryDecodable>::decode(&mut Cursor::new(&encoded), &base)?;
        let crate::Variant::Array(array) = &reference else {
            return Err("missing native typed array".into());
        };
        let observed = array
            .values()
            .element_capacity_bytes()
            .ok_or("native capacity overflow")?;
        assert!(observed > 0);
        let root179 = ByteBudget::control_bytes().expect("test root layout");
        let budget = ByteBudget::try_new(root179.checked_add(observed).expect("test quota total"))
            .expect("test budget admission");
        let scope = DecodeScope::new(&budget);
        let ctx = base.with_decode_scope(&scope);
        let decoded =
            <crate::Variant as BinaryDecodable>::decode(&mut Cursor::new(&encoded), &ctx)?;
        let owner = scope.finish(decoded);
        assert_eq!(
            budget.used_bytes(),
            observed + ByteBudget::control_bytes().expect("root layout"),
            "kind={kind}"
        );
        assert_eq!(owner.as_ref(), &reference);
        let blocked_scope = DecodeScope::new(&budget);
        let blocked_ctx = base.with_decode_scope(&blocked_scope);
        let blocked =
            <crate::Variant as BinaryDecodable>::decode(&mut Cursor::new(&encoded), &blocked_ctx);
        assert!(
            matches!(blocked, Err(error) if error.status() == StatusCode::BadEncodingLimitsExceeded),
            "kind={kind}"
        );
        drop(owner);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        let recovered =
            <crate::Variant as BinaryDecodable>::decode(&mut Cursor::new(&encoded), &blocked_ctx)?;
        let owner = blocked_scope.finish(recovered);
        assert_eq!(owner.as_ref(), &reference);
        assert_eq!(
            budget.used_bytes(),
            observed + ByteBudget::control_bytes().expect("root layout")
        );
        drop(owner);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
    }
    Ok(())
}

/// Destruction observes the original charge before its native payload disappears.
struct RetiredOwnerProbe {
    domain: ByteBudget,
    retired: Arc<AtomicUsize>,
    payload: [u8; 64],
}

impl Drop for RetiredOwnerProbe {
    fn drop(&mut self) {
        assert!(
            self.domain.used_bytes()
                >= std::mem::size_of::<Self>() + ByteBudget::control_bytes().expect("root layout")
        );
        assert_eq!(self.payload[0], 42);
        self.retired.fetch_add(1, Ordering::SeqCst);
    }
}

fn admitted_owner_probe(
    domain: &ByteBudget,
    retired: &Arc<AtomicUsize>,
) -> EncodingResult<super::admission::Decoded<Box<RetiredOwnerProbe>>> {
    let scope = DecodeScope::new(domain);
    scope.reserve_array::<RetiredOwnerProbe>(1)?;
    Ok(scope.finish(Box::new(RetiredOwnerProbe {
        domain: domain.clone(),
        retired: Arc::clone(retired),
        payload: [42; 64],
    })))
}

#[test]
fn native_decoded_merge_keeps_all_payloads_admitted_and_recovers(
) -> Result<(), Box<dyn std::error::Error>> {
    let bytes = std::mem::size_of::<RetiredOwnerProbe>();
    let root180 = ByteBudget::control_bytes().expect("test root layout");
    let domain = ByteBudget::try_new(root180.checked_add(2 * bytes).expect("test quota total"))
        .expect("test budget admission");
    let retired = Arc::new(AtomicUsize::new(0));
    let left = admitted_owner_probe(&domain, &retired)?;
    let right = admitted_owner_probe(&domain, &retired)?;
    let merged = left.merge(right, |left, right| (left, right))?;
    assert_eq!(
        domain.used_bytes(),
        2 * bytes + ByteBudget::control_bytes().expect("root layout")
    );
    assert!(domain.reserve(1).is_none());
    drop(merged);
    assert_eq!(retired.load(Ordering::SeqCst), 2);
    assert_eq!(
        domain.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    drop(admitted_owner_probe(&domain, &retired)?);
    assert_eq!(
        domain.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    Ok(())
}

#[test]
fn native_decoded_merge_rejects_different_domains_before_projection(
) -> Result<(), Box<dyn std::error::Error>> {
    let bytes = std::mem::size_of::<RetiredOwnerProbe>();
    let root181 = ByteBudget::control_bytes().expect("test root layout");
    let left_domain = ByteBudget::try_new(root181.checked_add(bytes).expect("test quota total"))
        .expect("test budget admission");
    let root182 = ByteBudget::control_bytes().expect("test root layout");
    let right_domain = ByteBudget::try_new(root182.checked_add(bytes).expect("test quota total"))
        .expect("test budget admission");
    let retired = Arc::new(AtomicUsize::new(0));
    let left = admitted_owner_probe(&left_domain, &retired)?;
    let right = admitted_owner_probe(&right_domain, &retired)?;
    let mut projected = false;
    let result = left.merge(right, |left, right| {
        projected = true;
        (left, right)
    });
    assert!(matches!(result, Err(StatusCode::BadInternalError)));
    assert!(!projected);
    assert_eq!(retired.load(Ordering::SeqCst), 2);
    assert_eq!(
        left_domain.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    assert_eq!(
        right_domain.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    Ok(())
}

#[test]
fn native_decoded_async_work_retains_credit_until_cancellation_and_completed_reply_retirement(
) -> Result<(), Box<dyn std::error::Error>> {
    let bytes = std::mem::size_of::<RetiredOwnerProbe>();
    let domain = {
        let root = ByteBudget::control_bytes().expect("test root layout");
        ByteBudget::try_new(root.checked_add(bytes).expect("test quota total"))
            .expect("test budget admission")
    };
    let retired = Arc::new(AtomicUsize::new(0));
    let owner = admitted_owner_probe(&domain, &retired)?;
    let mut work = Box::pin(owner.map_async(|owner, budget| async move {
        pending::<()>().await;
        drop(owner);
        Ok(DecodeScope::new(&budget).finish(()))
    }));
    let mut context = TaskContext::from_waker(Waker::noop());
    assert!(matches!(work.as_mut().poll(&mut context), Poll::Pending));
    assert_eq!(
        domain.used_bytes(),
        bytes + ByteBudget::control_bytes().expect("root layout")
    );
    assert!(domain.reserve(1).is_none());
    drop(work);
    assert_eq!(retired.load(Ordering::SeqCst), 1);
    assert_eq!(
        domain.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );

    let domain = {
        let root = ByteBudget::control_bytes().expect("test root layout");
        ByteBudget::try_new(root.checked_add(bytes * 2).expect("test quota total"))
            .expect("test budget admission")
    };
    let owner = admitted_owner_probe(&domain, &retired)?;
    let retired_for_reply = Arc::clone(&retired);
    let mut work = Box::pin(owner.map_async(move |owner, budget| async move {
        let reply = admitted_owner_probe(&budget, &retired_for_reply)?;
        drop(owner);
        Ok(reply)
    }));
    let Poll::Ready(reply) = work.as_mut().poll(&mut context) else {
        return Err("ready admitted work did not complete".into());
    };
    let reply = reply?;
    drop(work);
    assert_eq!(
        domain.used_bytes(),
        bytes + ByteBudget::control_bytes().expect("root layout"),
        "completed input backing must not retain phantom credit"
    );
    assert_eq!(retired.load(Ordering::SeqCst), 2);
    drop(reply);
    assert_eq!(retired.load(Ordering::SeqCst), 3);
    assert_eq!(
        domain.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    Ok(())
}

#[test]
fn native_completed_projection_rejects_foreign_domain_and_retires_both_actual_owners(
) -> EncodingResult<()> {
    let bytes = std::mem::size_of::<RetiredOwnerProbe>();
    let root183 = ByteBudget::control_bytes().expect("test root layout");
    let original = ByteBudget::try_new(root183.checked_add(bytes).expect("test quota total"))
        .expect("test budget admission");
    let root184 = ByteBudget::control_bytes().expect("test root layout");
    let foreign = ByteBudget::try_new(root184.checked_add(bytes).expect("test quota total"))
        .expect("test budget admission");
    let retired = Arc::new(AtomicUsize::new(0));
    let input = admitted_owner_probe(&original, &retired)?;
    let result = input.map_owned(|input, _| {
        drop(input);
        admitted_owner_probe(&foreign, &retired)
    });
    assert!(matches!(result, Err(error) if error.status() == StatusCode::BadInvalidArgument));
    assert_eq!(retired.load(Ordering::SeqCst), 2);
    assert_eq!(
        original.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    assert_eq!(
        foreign.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    Ok(())
}

#[test]
fn native_node_id_clone_admits_variable_backing_preserves_kinds_and_recovers(
) -> Result<(), Box<dyn std::error::Error>> {
    let mut oversized = Vec::with_capacity(512);
    oversized.extend_from_slice(&[0x00, 0xff, 0x42]);
    let cases = [
        (NodeId::new(2, 42u32), 0),
        (
            "ns=2;g=01234567-89ab-cdef-0123-456789abcdef".parse::<NodeId>()?,
            0,
        ),
        (NodeId::new(2, "水abc"), "水abc".len()),
        (NodeId::new(2, ByteString::from(oversized)), 3),
        (NodeId::new(2, UAString::null()), 0),
        (NodeId::new(2, UAString::from("")), 0),
        (NodeId::new(2, ByteString::null()), 0),
        (NodeId::new(2, ByteString::from(Vec::<u8>::new())), 0),
    ];
    for (source, bytes) in cases {
        let root185 = ByteBudget::control_bytes().expect("test root layout");
        let zero = ByteBudget::try_new(root185.checked_add(0).expect("test quota total"))
            .expect("test budget admission");
        let scope = DecodeScope::new(&zero);
        let refused = source.try_clone(&scope);
        if bytes > 0 {
            assert!(
                matches!(refused, Err(error) if error.status() == StatusCode::BadEncodingLimitsExceeded)
            );
        } else {
            assert_eq!(refused?.identifier, source.identifier);
        }
        assert_eq!(zero.used_bytes(), root185);
        let root186 = ByteBudget::control_bytes().expect("test root layout");
        let budget = ByteBudget::try_new(root186.checked_add(bytes).expect("test quota total"))
            .expect("test budget admission");
        let scope = DecodeScope::new(&budget);
        let value = source.try_clone(&scope)?;
        let cloned = scope.finish(value);
        assert_eq!(cloned.as_ref(), &source);
        assert_eq!(budget.used_bytes(), bytes + root186);
        if bytes > 0 {
            assert!(budget.reserve(1).is_none());
        }
        drop(cloned);
        assert_eq!(budget.used_bytes(), root186);
        let scope = DecodeScope::new(&budget);
        let value = source.try_clone(&scope)?;
        let recovered = scope.finish(value);
        assert_eq!(recovered.as_ref(), &source);
        drop(recovered);
        assert_eq!(budget.used_bytes(), root186);
    }
    Ok(())
}

#[test]
fn context_view_contract_scope_rebinding_preserves_current_depth() -> EncodingResult<()> {
    let root187 = ByteBudget::control_bytes().expect("test root layout");
    let budget = ByteBudget::try_new(root187.checked_add(4096).expect("test quota total"))
        .expect("test budget admission");
    let mut owned = ContextOwned::new_default(
        crate::namespaces::NamespaceMap::try_default().expect("test namespace root admission"),
        crate::DecodingOptions::default(),
    );
    owned.options_mut().decoding_depth_gauge =
        std::borrow::Cow::Owned(crate::DepthGauge::minimal());
    let root = owned.context();
    let first_scope = DecodeScope::new(&budget);
    let first = root.with_decode_scope(&first_scope);
    let _entered = first.options().depth_lock()?;
    let next_scope = DecodeScope::new(&budget);
    let nested = first.with_decode_scope(&next_scope);
    assert!(
        nested.options().depth_lock().is_err(),
        "rebinding allocation scope reset the active decode depth"
    );
    Ok(())
}

#[test]
fn context_view_contract_zero_offset_preserves_current_depth() -> EncodingResult<()> {
    let mut owned = ContextOwned::new_default(
        crate::namespaces::NamespaceMap::try_default().expect("test namespace root admission"),
        crate::DecodingOptions::default(),
    );
    owned.options_mut().client_offset = chrono::Duration::seconds(1);
    owned.options_mut().decoding_depth_gauge =
        std::borrow::Cow::Owned(crate::DepthGauge::minimal());
    let root = owned.context();
    let _entered = root.options().depth_lock()?;
    let zero_offset = root.with_zero_offset();
    assert!(
        zero_offset.options().depth_lock().is_err(),
        "zero-offset context reset the active decode depth"
    );
    Ok(())
}

#[test]
fn scoped_vector_admission_precedes_elements_and_failed_allocation_retains_no_credit(
) -> EncodingResult<()> {
    let root188 = ByteBudget::control_bytes().expect("test root layout");
    let refused = ByteBudget::try_new(root188.checked_add(255).expect("test quota total"))
        .expect("test budget admission");
    let scope = DecodeScope::new(&refused);
    assert!(
        matches!(scope.vector::<[u8; 128]>(2), Err(error) if error.status() == StatusCode::BadEncodingLimitsExceeded)
    );
    assert_eq!(refused.used_bytes(), root188);
    let root189 = ByteBudget::control_bytes().expect("test root layout");
    let budget = ByteBudget::try_new(root189.checked_add(256).expect("test quota total"))
        .expect("test budget admission");
    let scope = DecodeScope::new(&budget);
    let mut values = scope.vector::<[u8; 128]>(2)?;
    assert_eq!(budget.used_bytes(), 256 + root189);
    values.push([1; 128]);
    values.push([2; 128]);
    assert!(
        matches!(scope.vector::<u8>(1), Err(error) if error.status() == StatusCode::BadEncodingLimitsExceeded)
    );
    assert_eq!(
        budget.used_bytes(),
        256 + ByteBudget::control_bytes().expect("root layout")
    );
    let values = scope.finish(values);
    assert_eq!(values.len(), 2);
    drop(values);
    assert_eq!(
        budget.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    Ok(())
}

#[test]
fn contextual_clone_cannot_relabel_shared_body_or_credential_backing_as_another_domain(
) -> Result<(), Box<dyn std::error::Error>> {
    let root190 = ByteBudget::control_bytes().expect("test root layout");
    let original = ByteBudget::try_new(root190.checked_add(4096).expect("test quota total"))
        .expect("test budget admission");
    let root191 = ByteBudget::control_bytes().expect("test root layout");
    let foreign = ByteBudget::try_new(root191.checked_add(4096).expect("test quota total"))
        .expect("test budget admission");
    let body = ExtensionObject::build(DecodeScope::new(&original), |_| {
        Ok(Range {
            low: 0.0,
            high: 10.0,
        })
    })?;
    let typed = ExtensionBody::<Range>::try_from(body.clone())
        .map_err(|_| "Range fixture did not produce the declared typed body")?;
    let retained = original.used_bytes();
    let denied_scope = DecodeScope::new(&foreign);
    assert!(
        matches!(body.try_clone(&denied_scope), Err(error) if error.status() == StatusCode::BadInvalidArgument)
    );
    assert!(
        matches!(typed.try_clone(&denied_scope), Err(error) if error.status() == StatusCode::BadInvalidArgument)
    );
    let value = DataValue::value_only(Variant::ExtensionObject(body.clone()));
    assert!(
        matches!(Decoded::cloned(&value, DecodeScope::new(&foreign)),
        Err(error) if error.status() == StatusCode::BadInvalidArgument)
    );
    assert_eq!(
        foreign.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    assert_eq!(original.used_bytes(), retained);
    let copied = Decoded::cloned(&value, DecodeScope::new(&original))?;
    drop(value);
    drop(typed);
    drop(body);
    assert_eq!(original.used_bytes(), retained);
    drop(copied);
    assert_eq!(
        original.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    let credential =
        SessionAuthenticationToken::new(&NodeId::new(0, "opaque-test-credential"), &original)
            .map_err(|status| format!("credential fixture failed: {status}"))?;
    assert!(
        matches!(credential.try_clone(&denied_scope), Err(error) if error.status() == StatusCode::BadInvalidArgument)
    );
    assert_eq!(
        foreign.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    let observer = credential.try_clone(&DecodeScope::new(&original))?;
    drop(credential);
    assert!(original.used_bytes() > ByteBudget::control_bytes().expect("root layout"));
    drop(observer);
    assert_eq!(
        original.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    Ok(())
}

#[test]
fn nonstandard_data_encoding_keeps_its_original_name_owner_and_contextual_domain(
) -> EncodingResult<()> {
    let root192 = ByteBudget::control_bytes().expect("test root layout");
    let budget = ByteBudget::try_new(root192.checked_add(4096).expect("test quota total"))
        .expect("test budget admission");
    let scope = DecodeScope::new(&budget);
    let name = crate::QualifiedName::new(2, "VendorEncoding");
    let encoding = crate::DataEncoding::try_from((&name, &scope))?;
    let retained = budget.used_bytes();
    assert!(retained > root192);
    drop(scope);
    let observer = encoding.clone();
    drop(encoding);
    assert_eq!(budget.used_bytes(), retained);
    let root193 = ByteBudget::control_bytes().expect("test root layout");
    let foreign = ByteBudget::try_new(root193.checked_add(4096).expect("test quota total"))
        .expect("test budget admission");
    assert!(matches!(observer.try_clone(&DecodeScope::new(&foreign)),
        Err(error) if error.status() == StatusCode::BadInvalidArgument));
    assert_eq!(foreign.used_bytes(), root193);
    let copied = observer.try_clone(&DecodeScope::new(&budget))?;
    drop(observer);
    assert_eq!(budget.used_bytes(), retained);
    drop(copied);
    assert_eq!(budget.used_bytes(), root193);
    let root194 = ByteBudget::control_bytes().expect("test root layout");
    let empty = ByteBudget::try_new(root194.checked_add(0).expect("test quota total"))
        .expect("test budget admission");
    for name in ["", "Default Binary", "Default XML", "Default JSON"] {
        let qualified = crate::QualifiedName::new(0, name);
        let result = crate::DataEncoding::try_from((&qualified, &DecodeScope::new(&empty)))?;
        assert!(!matches!(result, crate::DataEncoding::Other(_)));
    }
    assert_eq!(
        empty.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    Ok(())
}
