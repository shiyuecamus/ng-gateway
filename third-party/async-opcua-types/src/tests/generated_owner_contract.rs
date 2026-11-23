#[cfg(feature = "json")]
use crate::json::JsonWriter;
use std::io::Cursor;

#[test]
fn actual_self_generated_model_and_registry_roundtrip() -> Result<(), Box<dyn std::error::Error>> {
    let mut owner = crate::ContextOwned::new_default(
        crate::namespaces::NamespaceMap::try_default().expect("test namespace root admission"),
        crate::DecodingOptions::default(),
    );
    let mut namespaces = owner.namespaces().clone();
    let index = namespaces.add_namespace("urn:ng-gateway:type-owner-contract")?;
    owner.set_namespaces(namespaces)?;
    owner
        .loaders_mut()
        .add_type_loader(crate::generated::owner_model::GeneratedTypeLoader);
    let budget = owner.allocation_budget().clone();
    let baseline = budget.used_bytes();
    let prototype = crate::generated::owner_model::counter::Counter {
        count: 0xfedc_ba98,
        label: "actual owner 水".into(),
    };
    let object = crate::extension_object::ExtensionObject::build(
        owner.context().allocation_scope()?,
        |scope| crate::admission::cloning::AdmittedClone::try_clone(&prototype, scope),
    )?;
    let charged = budget.used_bytes();
    assert!(charged > baseline);
    assert_eq!(
        object
            .binary_type_id()
            .try_resolve(owner.namespaces())
            .as_deref(),
        Some(&crate::NodeId::new(index, 6001u32))
    );
    let observer = object.clone();
    assert_eq!(budget.used_bytes(), charged);
    assert!(std::ptr::eq(
        object
            .inner_as::<crate::generated::owner_model::counter::Counter>()
            .ok_or("missing original model")?,
        observer
            .inner_as::<crate::generated::owner_model::counter::Counter>()
            .ok_or("missing shared model")?,
    ));
    {
        let context = owner.context();
        let mut wire = Vec::new();
        crate::BinaryEncodable::encode(&object, &mut wire, &context)?;
        let decoded: crate::extension_object::ExtensionObject =
            crate::BinaryDecodable::decode(&mut Cursor::new(&wire), &context)?;
        assert_eq!(
            decoded.inner_as::<crate::generated::owner_model::counter::Counter>(),
            Some(&prototype)
        );
    }
    #[cfg(feature = "json")]
    {
        let context = owner.context();
        let mut wire = Vec::new();
        {
            let mut writer =
                crate::json::JsonStreamWriter::new(&mut wire as &mut dyn std::io::Write);
            crate::json::JsonEncodable::encode(&object, &mut writer, &context)?;
            writer.finish_document()?;
        }
        let mut input = Cursor::new(&wire);
        let mut reader = crate::json::JsonStreamReader::new(&mut input as &mut dyn std::io::Read);
        let decoded: crate::extension_object::ExtensionObject =
            crate::json::JsonDecodable::decode(&mut reader, &context)?;
        assert_eq!(
            decoded.inner_as::<crate::generated::owner_model::counter::Counter>(),
            Some(&prototype)
        );
    }
    #[cfg(feature = "xml")]
    {
        let context = owner.context();
        let mut wire = Vec::new();
        {
            let mut writer = opcua_xml::encoding::writer::XmlStreamWriter::new(
                &mut wire as &mut dyn std::io::Write,
            );
            crate::xml::encoding::XmlEncodable::encode(&object, &mut writer, &context)?;
        }
        let decoded: crate::extension_object::ExtensionObject =
            crate::fixtures::decode_xml_body(&wire, &context)?;
        assert_eq!(
            decoded.inner_as::<crate::generated::owner_model::counter::Counter>(),
            Some(&prototype)
        );
    }
    let choice = crate::generated::owner_model::choice::Choice::On;
    let mut wire = Vec::new();
    crate::BinaryEncodable::encode(&choice, &mut wire, &owner.context())?;
    let decoded: crate::generated::owner_model::choice::Choice =
        crate::BinaryDecodable::decode(&mut Cursor::new(&wire), &owner.context())?;
    assert_eq!(decoded, choice);
    let typed = crate::extension_object::body::ExtensionBody::<
        crate::generated::owner_model::counter::Counter,
    >::try_from(object)
    .map_err(|_| "generated typed projection lost its model identity")?;
    assert!(ng_gateway_runtime::admission::ByteBudget::is_same_domain(
        typed.allocation_budget(),
        &budget
    ));
    let address = typed.as_ref() as *const crate::generated::owner_model::counter::Counter;
    drop(observer);
    let unique: crate::admission::Decoded<Box<crate::generated::owner_model::counter::Counter>> =
        crate::admission::Decoded::try_from(typed)?;
    assert!(std::ptr::eq(unique.as_ref().as_ref(), address));
    assert_eq!(unique.count, prototype.count);
    drop(unique);
    assert_eq!(budget.used_bytes(), baseline);
    drop(owner);
    assert_eq!(
        budget.used_bytes(),
        ng_gateway_runtime::admission::ByteBudget::control_bytes().expect("root layout")
    );
    Ok(())
}
