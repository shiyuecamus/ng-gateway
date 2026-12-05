#[path = "fixtures/generated_qualified_event/generated.rs"]
mod generated_event;
#[cfg(test)]
mod tests {
    use super::generated_event::DemoEvent;
    use ng_gateway_runtime::admission::ByteBudget;
    use opcua_nodes::{events::event::Event, DefaultTypeTree};
    use opcua_types::{
        namespaces::NamespaceMap, numeric_range::NumericRange, AttributeId, ByteString, DateTime,
        NodeClass, ObjectTypeId, QualifiedName, Variant,
    };
    use std::error::Error as StdError;

    #[test]
    fn actual_generated_qualified_fields_select_exact_namespaces() -> Result<(), Box<dyn StdError>>
    {
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(1024 * 1024).expect("test quota total"))
                .expect("test budget admission")
        };
        let mut map = NamespaceMap::new(budget.clone());
        for uri in ["urn:B", "urn:events", "urn:A"] {
            map.add_namespace(uri)?;
        }
        let type_id = DemoEvent::event_type_id(&map)?;
        let mut tree = DefaultTypeTree::new(map.clone());
        tree.add_type_node(
            &type_id,
            &ObjectTypeId::BaseEventType.into(),
            NodeClass::ObjectType,
        );
        let mut event = DemoEvent::new_event(
            type_id,
            ByteString::from(vec![1u8]),
            "generated",
            &map,
            DateTime::now(),
        )?;
        event.ua_encoded_e70fd9aede128ae293ae5d67e764594a576bad3eb6a6bbb742006af7c13159f6 = 100;
        event.ua_encoded_ac185099a27a73a2fcc5e8643faa9ad34885624f7bb23938b73b934daff99c1b = 101;
        event.ua_encoded_4d558197e00d77ed95520975ebf7935bd043a7a6876958b87d6e85cf19412370 = 102;
        event.ua_encoded_40e3d896cb48ace5ea570eed7744b243e341544744263ee8882aa3b432ec8f5d = 103;
        event.ua_encoded_e8f5ea15fe35e285c53814d4b099577f46213dc3f92276dd29a4832de86da663 = 104;
        assert_eq!(
            event
                .select_field(
                    &tree,
                    &ObjectTypeId::BaseEventType.into(),
                    AttributeId::Value,
                    &NumericRange::default(),
                    &[QualifiedName::new(
                        map.get_index("urn:A").ok_or("URI missing")?,
                        "Shared"
                    )]
                )?
                .as_ref(),
            &Variant::from(100i32)
        );
        assert_eq!(
            event
                .select_field(
                    &tree,
                    &ObjectTypeId::BaseEventType.into(),
                    AttributeId::Value,
                    &NumericRange::default(),
                    &[QualifiedName::new(
                        map.get_index("urn:B").ok_or("URI missing")?,
                        "Shared"
                    )]
                )?
                .as_ref(),
            &Variant::from(101i32)
        );
        assert_eq!(
            event
                .select_field(
                    &tree,
                    &ObjectTypeId::BaseEventType.into(),
                    AttributeId::Value,
                    &NumericRange::default(),
                    &[QualifiedName::new(
                        map.get_index("urn:A").ok_or("URI missing")?,
                        "Base"
                    )]
                )?
                .as_ref(),
            &Variant::from(102i32)
        );
        assert_eq!(
            event
                .select_field(
                    &tree,
                    &ObjectTypeId::BaseEventType.into(),
                    AttributeId::Value,
                    &NumericRange::default(),
                    &[QualifiedName::new(
                        map.get_index("urn:A").ok_or("URI missing")?,
                        "CaseField"
                    )]
                )?
                .as_ref(),
            &Variant::from(103i32)
        );
        assert_eq!(
            event
                .select_field(
                    &tree,
                    &ObjectTypeId::BaseEventType.into(),
                    AttributeId::Value,
                    &NumericRange::default(),
                    &[QualifiedName::new(
                        map.get_index("urn:A").ok_or("URI missing")?,
                        "case_field"
                    )]
                )?
                .as_ref(),
            &Variant::from(104i32)
        );
        assert_eq!(
            event
                .select_field(
                    &tree,
                    &ObjectTypeId::BaseEventType.into(),
                    AttributeId::Value,
                    &NumericRange::default(),
                    &["Shared".into()]
                )?
                .as_ref(),
            &Variant::Empty
        );
        Ok(())
    }
}
