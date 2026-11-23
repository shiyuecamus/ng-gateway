//! Regression inputs for independently retained dynamic ExtensionObject bodies.

use crate::{admission::DecodeScope, ContextOwned, Error, NodeId, ObjectId, Range, StatusCode};
use ng_gateway_runtime::admission::ByteBudget;
use std::{
    fmt,
    io::{Cursor, Write},
    mem::size_of,
    ptr,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
};

#[test]
fn extension_body_contract_decoded_body_outlives_its_parent_scope() -> Result<(), Error> {
    let root204 = ByteBudget::control_bytes().expect("test root layout");
    let budget = ByteBudget::try_new(root204.checked_add(4096).expect("test quota total"))
        .expect("test budget admission");
    let object = {
        let scope = DecodeScope::new(&budget);
        let owner = ContextOwned::new_default(
            crate::namespaces::NamespaceMap::try_default().expect("test namespace root admission"),
            crate::DecodingOptions::default(),
        );
        let root = owner.context();
        let context = root.with_decode_scope(&scope);
        context.load_from_binary(
            &NodeId::from(ObjectId::RangeEncodingDefaultBinary),
            &mut Cursor::new([0_u8; 16]),
            Some(16),
        )?
    };
    assert!(object.inner_as::<Range>().is_some());
    assert!(
        budget.used_bytes() >= size_of::<Range>() + root204,
        "decoded body outlived its original byte credit"
    );
    drop(object);
    assert_eq!(budget.used_bytes(), root204);
    Ok(())
}

#[test]
fn extension_body_contract_clone_shares_original_backing() -> Result<(), Error> {
    let root205 = ByteBudget::control_bytes().expect("test root layout");
    let budget = ByteBudget::try_new(root205.checked_add(4096).expect("test quota total"))
        .expect("test budget admission");
    let scope = DecodeScope::new(&budget);
    let owner = ContextOwned::new_default(
        crate::namespaces::NamespaceMap::try_default().expect("test namespace root admission"),
        crate::DecodingOptions::default(),
    );
    let root = owner.context();
    let context = root.with_decode_scope(&scope);
    let original = context.load_from_binary(
        &NodeId::from(ObjectId::RangeEncodingDefaultBinary),
        &mut Cursor::new([0_u8; 16]),
        Some(16),
    )?;
    let bytes = budget.used_bytes();
    let observer = original.clone();
    let original_body = original
        .inner_as::<Range>()
        .ok_or_else(|| Error::new(StatusCode::BadTypeMismatch, "missing original Range body"))?;
    let observed_body = observer
        .inner_as::<Range>()
        .ok_or_else(|| Error::new(StatusCode::BadTypeMismatch, "missing observed Range body"))?;
    assert!(
        ptr::eq(original_body, observed_body),
        "cloning an ExtensionObject allocated a different concrete body"
    );
    assert_eq!(budget.used_bytes(), bytes);
    drop(original);
    drop(scope);
    assert_eq!(budget.used_bytes(), bytes);
    drop(observer);
    assert_eq!(
        budget.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    Ok(())
}

#[test]
fn extension_body_contract_concrete_payload_denial_precedes_decode_and_exact_budget_succeeds(
) -> Result<(), Error> {
    let root206 = ByteBudget::control_bytes().expect("test root layout");
    let budget = ByteBudget::try_new(
        root206
            .checked_add(size_of::<Range>() - 1)
            .expect("test quota total"),
    )
    .expect("test budget admission");
    let scope = DecodeScope::new(&budget);
    let owner = ContextOwned::new_default(
        crate::namespaces::NamespaceMap::try_default().expect("test namespace root admission"),
        crate::DecodingOptions::default(),
    );
    let root = owner.context();
    let context = root.with_decode_scope(&scope);
    let mut input = Cursor::new([0_u8; 16]);
    let result = context.load_from_binary(
        &NodeId::from(ObjectId::RangeEncodingDefaultBinary),
        &mut input,
        Some(16),
    );
    assert!(
        matches!(result, Err(error) if error.status() == StatusCode::BadEncodingLimitsExceeded),
        "concrete Box payload bypassed original byte admission"
    );
    assert_eq!(input.position(), 0);
    drop(scope);
    assert_eq!(
        budget.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    let exact =
        ByteBudget::try_new(root206 + size_of::<Range>()).expect("exact concrete payload budget");
    let exact_scope = DecodeScope::new(&exact);
    let context = root.with_decode_scope(&exact_scope);
    let mut input = Cursor::new([0_u8; 16]);
    let body = context.load_from_binary(
        &NodeId::from(ObjectId::RangeEncodingDefaultBinary),
        &mut input,
        Some(16),
    )?;
    assert_eq!(input.position(), 16);
    assert!(body.inner_as::<Range>().is_some());
    assert_eq!(exact.used_bytes(), exact.limit());
    drop(body);
    drop(exact_scope);
    assert_eq!(exact.used_bytes(), root206);
    Ok(())
}

#[cfg(not(feature = "xml"))]
#[test]
fn extension_body_contract_opaque_xml_keeps_original_credit_without_xml_parser(
) -> Result<(), Box<dyn std::error::Error>> {
    for raw in [b"".as_slice(), b"<Value>opaque</Value>".as_slice()] {
        let root207 = ByteBudget::control_bytes().expect("test root layout");
        let budget = ByteBudget::try_new(root207.checked_add(4096).expect("test quota total"))
            .expect("test budget admission");
        let owner = ContextOwned::new_default(
            crate::namespaces::NamespaceMap::try_default().expect("test namespace root admission"),
            crate::DecodingOptions::default(),
        );
        let base = owner.context();
        let node = NodeId::new(2, 70000u32);
        let mut wire = Vec::new();
        crate::BinaryEncodable::encode(&node, &mut wire, &base)?;
        wire.push(2);
        wire.extend_from_slice(&i32::try_from(raw.len())?.to_le_bytes());
        wire.extend_from_slice(raw);
        let object = {
            let scope = DecodeScope::new(&budget);
            crate::BinaryDecodable::decode(&mut Cursor::new(wire), &base.with_decode_scope(&scope))?
        };
        let object: super::ExtensionObject = object;
        let body = object
            .inner_as::<crate::XmlBody>()
            .ok_or("missing opaque XML body")?;
        assert_eq!(body.raw_body(), raw);
        assert_eq!(body.encoding_id(), &node);
        let bytes = root207
            + crate::fixtures::body_storage::<crate::XmlBody>()
            + raw.len()
            + "XmlElement".len();
        assert_eq!(budget.used_bytes(), bytes);
        let observer = object.clone();
        drop(object);
        assert_eq!(budget.used_bytes(), bytes);
        drop(observer);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
    }
    Ok(())
}

/// An inline published payload deliberately has no Clone implementation.
struct NonCloneBody {
    /// A standard codec payload keeps these tests independent of custom wire parsing.
    value: Range,
    /// The concrete Box must remain large enough to exercise Box admission independently.
    inline: [u8; 4096],
    /// Drop observes the original domain while the actual Box still exists.
    budget: ByteBudget,
    /// Exactly one final payload retirement is observable outside every body handle.
    drops: Arc<AtomicUsize>,
    /// Publication records the original inline address rather than a copied value.
    published: Arc<AtomicUsize>,
}

impl fmt::Debug for NonCloneBody {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("NonCloneBody")
            .finish_non_exhaustive()
    }
}

impl PartialEq for NonCloneBody {
    fn eq(&self, other: &Self) -> bool {
        self.value == other.value
    }
}

impl crate::UaNullable for NonCloneBody {}

impl Drop for NonCloneBody {
    fn drop(&mut self) {
        assert!(
            self.budget.used_bytes()
                >= size_of::<Self>() + ByteBudget::control_bytes().expect("root layout")
        );
        let address = self.published.load(Ordering::Acquire);
        if address != 0 {
            assert_eq!(self.inline.as_ptr() as usize, address);
        }
        self.drops.fetch_add(1, Ordering::AcqRel);
    }
}

impl crate::BinaryEncodable for NonCloneBody {
    fn byte_len(&self, context: &crate::Context<'_>) -> usize {
        crate::BinaryEncodable::byte_len(&self.value, context)
    }
    fn encode<W: Write + ?Sized>(
        &self,
        output: &mut W,
        context: &crate::Context<'_>,
    ) -> Result<(), Error> {
        crate::BinaryEncodable::encode(&self.value, output, context)
    }
}

impl crate::ExpandedMessageInfo for NonCloneBody {
    fn full_type_id(&self) -> crate::ExpandedNodeId {
        crate::ExpandedMessageInfo::full_type_id(&self.value)
    }
    fn full_json_type_id(&self) -> crate::ExpandedNodeId {
        crate::ExpandedMessageInfo::full_json_type_id(&self.value)
    }
    fn full_xml_type_id(&self) -> crate::ExpandedNodeId {
        crate::ExpandedMessageInfo::full_xml_type_id(&self.value)
    }
    fn full_data_type_id(&self) -> crate::ExpandedNodeId {
        crate::ExpandedMessageInfo::full_data_type_id(&self.value)
    }
}

#[cfg(feature = "json")]
impl crate::json::JsonEncodable for NonCloneBody {
    fn encode(
        &self,
        output: &mut crate::json::JsonStreamWriter<&mut dyn Write>,
        context: &crate::Context<'_>,
    ) -> Result<(), Error> {
        crate::json::JsonEncodable::encode(&self.value, output, context)
    }
}

#[cfg(feature = "xml")]
impl crate::xml::encoding::XmlType for NonCloneBody {
    const TAG: &'static str = "Range";
}

#[cfg(feature = "xml")]
impl crate::xml::encoding::XmlEncodable for NonCloneBody {
    fn encode(
        &self,
        output: &mut opcua_xml::encoding::writer::XmlStreamWriter<&mut dyn Write>,
        context: &crate::Context<'_>,
    ) -> Result<(), Error> {
        crate::xml::encoding::XmlEncodable::encode(&self.value, output, context)
    }
}

#[test]
fn extension_body_contract_nonclone_mismatch_shared_and_unique_keep_box() -> Result<(), Error> {
    let root208 = ByteBudget::control_bytes().expect("test root layout");
    let budget = ByteBudget::try_new(root208.checked_add(32 * 1024).expect("test quota total"))
        .expect("test budget admission");
    let drops = Arc::new(AtomicUsize::new(0));
    let published = Arc::new(AtomicUsize::new(0));
    let object = super::ExtensionObject::build(DecodeScope::new(&budget), |_| {
        Ok(NonCloneBody {
            value: Range {
                low: 1.0,
                high: 2.0,
            },
            inline: [7; 4096],
            budget: budget.clone(),
            drops: Arc::clone(&drops),
            published: Arc::clone(&published),
        })
    })?;
    let payload = object
        .inner_as::<NonCloneBody>()
        .ok_or_else(|| Error::decoding("Missing non-Clone fixture"))?;
    let address = payload.inline.as_ptr() as usize;
    published.store(address, Ordering::Release);
    let charged = budget.used_bytes();
    let object = match super::body::ExtensionBody::<Range>::try_from(object) {
        Err(original) => original,
        Ok(_) => {
            return Err(Error::decoding(
                "Typed mismatch discarded the original body",
            ))
        }
    };
    assert_eq!(
        object
            .inner_as::<NonCloneBody>()
            .map(|value| value.inline.as_ptr() as usize),
        Some(address)
    );
    assert_eq!(budget.used_bytes(), charged);
    let typed = super::body::ExtensionBody::<NonCloneBody>::try_from(object)
        .map_err(|_| Error::decoding("Non-Clone type projection failed"))?;
    let observer = typed.clone();
    assert!(
        matches!(crate::admission::Decoded::<Box<NonCloneBody>>::try_from(typed), Err(error) if error.status() == StatusCode::BadInvalidState)
    );
    assert_eq!(budget.used_bytes(), charged);
    assert_eq!(drops.load(Ordering::Acquire), 0);
    let owned = crate::admission::Decoded::<Box<NonCloneBody>>::try_from(observer)?;
    assert_eq!(owned.inline.as_ptr() as usize, address);
    assert_eq!(
        budget.used_bytes(),
        size_of::<NonCloneBody>() + ByteBudget::control_bytes().expect("root layout")
    );
    let reshared = super::body::ExtensionBody::from(owned);
    assert_eq!(budget.used_bytes(), charged);
    let owned = crate::admission::Decoded::<Box<NonCloneBody>>::try_from(reshared)?;
    assert_eq!(owned.inline.as_ptr() as usize, address);
    assert_eq!(
        budget.used_bytes(),
        size_of::<NonCloneBody>() + ByteBudget::control_bytes().expect("root layout")
    );
    drop(owned);
    assert_eq!(drops.load(Ordering::Acquire), 1);
    assert_eq!(
        budget.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    Ok(())
}

#[test]
fn extension_body_contract_box_quota_rejects_before_nonclone_factory() {
    let root209 = ByteBudget::control_bytes().expect("test root layout");
    let budget = ByteBudget::try_new(root209.checked_add(512).expect("test quota total"))
        .expect("test budget admission");
    let calls = AtomicUsize::new(0);
    let result = super::ExtensionObject::build(DecodeScope::new(&budget), |_| {
        calls.fetch_add(1, Ordering::AcqRel);
        Ok(NonCloneBody {
            value: Range::default(),
            inline: [0; 4096],
            budget: budget.clone(),
            drops: Arc::new(AtomicUsize::new(0)),
            published: Arc::new(AtomicUsize::new(0)),
        })
    });
    assert!(
        matches!(result, Err(error) if error.status() == StatusCode::BadEncodingLimitsExceeded)
    );
    assert_eq!(calls.load(Ordering::Acquire), 0);
    assert_eq!(
        budget.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
}

#[test]
fn extension_body_contract_shared_nan_preserves_partial_equality() -> Result<(), Error> {
    let root210 = ByteBudget::control_bytes().expect("test root layout");
    let budget = ByteBudget::try_new(root210.checked_add(1024).expect("test quota total"))
        .expect("test budget admission");
    let value = super::ExtensionObject::build(DecodeScope::new(&budget), |_| {
        Ok(Range {
            low: f64::NAN,
            high: 2.0,
        })
    })?;
    assert_ne!(value, value.clone());
    drop(value);
    assert_eq!(
        budget.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    Ok(())
}
