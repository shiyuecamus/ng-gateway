//! Test inputs are copied into the actual Context domain before an owned body is published.

use crate::{
    admission::{cloning::AdmittedClone, DecodeScope},
    custom::{EncodingIds, ParentIds, StructTypeInfo, TypeInfo},
    extension_object::{body::ExtensionBody, DynEncodable, ExtensionObject},
    Context, Error, NodeId, StatusCode, StructureDefinition,
};

/// Measure the concrete body Box payload; private shared-wrapper metadata is unmeasured.
pub(crate) fn body_storage<T>() -> usize {
    std::mem::size_of::<T>()
}

/// Admit the operation's real output before cloning its independent prototype input.
pub(crate) fn body<T: DynEncodable + AdmittedClone>(
    prototype: &T,
    context: &Context<'_>,
) -> ExtensionObject {
    let scope = context
        .allocation_scope()
        .expect("body fixture must borrow the original Context domain");
    ExtensionObject::build(scope, |scope| prototype.try_clone(scope))
        .expect("body fixture must fit its actual original Context admission")
}

/// Build cache metadata from independent fixture inputs under the hierarchy's actual domain.
pub(crate) fn structure_info(
    prototype: &StructureDefinition,
    name: &str,
    ids: Option<EncodingIds>,
    is_abstract: bool,
    node_id: &NodeId,
    parents: &ParentIds,
) -> Result<TypeInfo, Error> {
    let budget = parents.allocation_budget();
    let ids = ids.ok_or_else(|| Error::decoding("Missing structured encoding identifiers"))?;
    let object =
        ExtensionObject::build(DecodeScope::new(budget), |scope| prototype.try_clone(scope))?;
    let definition = ExtensionBody::try_from(object).map_err(|_| {
        Error::new(
            StatusCode::BadTypeMismatch,
            "Fixture structure kind changed",
        )
    })?;
    let scope = DecodeScope::new(budget);
    scope.reserve_array::<u8>(name.len())?;
    let name = scope.finish(name.to_owned());
    let scope = DecodeScope::new(budget);
    let ids = ids.try_clone(&scope)?;
    let ids = scope.finish(ids);
    StructTypeInfo::from_definition(definition, name, ids, is_abstract, node_id, parents)
        .map(TypeInfo::from)
}

/// Supply a complete test document while decoding exactly the original body under its given context.
/// Header/footer streams are chained around the borrowed body; the fixture is not charged as output.
#[cfg(feature = "xml")]
pub(crate) fn decode_xml_body<T: crate::xml::encoding::XmlDecodable>(
    body: &[u8],
    context: &Context<'_>,
) -> crate::EncodingResult<T> {
    let start = format!("<{}>", T::TAG);
    let end = format!("</{}>", T::TAG);
    let mut input =
        std::io::Read::chain(std::io::Read::chain(start.as_bytes(), body), end.as_bytes());
    let mut reader =
        opcua_xml::encoding::reader::XmlStreamReader::new(&mut input as &mut dyn std::io::Read);
    if !matches!(reader.next_event()?, quick_xml::events::Event::Start(_)) {
        return Err(Error::decoding("Missing current XML fixture element"));
    }
    let value = T::decode(&mut reader, context)?;
    if !matches!(reader.next_event()?, quick_xml::events::Event::Eof) {
        return Err(Error::decoding(
            "XML fixture decoder did not consume the current element",
        ));
    }
    Ok(value)
}
