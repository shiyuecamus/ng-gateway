use crate::TypeTree;
use opcua_types::namespaces::NamespaceMap;
use opcua_types::numeric_range::NumericRange;
use opcua_types::{
    admission::{DecodeScope, Decoded},
    EncodingResult,
};
use opcua_types::{
    event_field::EventField, AttributeId, ByteString, DateTime, LocalizedText, NodeId,
    ObjectTypeId, QualifiedName, TimeZoneDataType, UAString, Variant,
};

/// Trait implemented by all events.
///
/// This is used repeatedly when publishing event notifications to
/// clients.
pub trait Event: EventField {
    /// Get a field from the event. Should return [`Variant::Empty`]
    /// if the field is not valid for the event.
    fn select_field(
        &self,
        type_tree: &dyn TypeTree,
        type_definition_id: &NodeId,
        attribute_id: AttributeId,
        index_range: &NumericRange,
        browse_path: &[QualifiedName],
    ) -> EncodingResult<Decoded<Variant>> {
        if !type_tree
            .namespaces()
            .contains_index(self.event_type_id().namespace)
        {
            return Ok(
                DecodeScope::new(type_tree.namespaces().allocation_budget()).finish(Variant::Empty)
            );
        }
        if type_definition_id != &ObjectTypeId::BaseEventType
            && !type_tree.is_subtype_of(self.event_type_id(), type_definition_id)
        {
            return Ok(
                DecodeScope::new(type_tree.namespaces().allocation_budget()).finish(Variant::Empty)
            );
        }
        self.select_value(
            type_tree.namespaces(),
            attribute_id,
            index_range,
            browse_path,
        )
    }

    /// Get the `Time` of this event.
    fn time(&self) -> &DateTime;

    /// Get the event type ID of this event.
    fn event_type_id(&self) -> &NodeId;
}

#[derive(Debug, Default)]
/// This corresponds to BaseEventType definition in OPC UA Part 5
pub struct BaseEventType {
    /// A unique identifier for an event, e.g. a GUID in a byte string
    pub event_id: ByteString,
    /// Event type describes the type of event
    pub event_type: NodeId,
    /// Source node identifies the node that the event originated from or null.
    pub source_node: NodeId,
    /// Source name provides the description of the source of the event,
    /// e.g. the display of the event source
    pub source_name: UAString,
    /// Time provides the time the event occurred. As close
    /// to the event generator as possible.
    pub time: DateTime,
    /// Receive time provides the time the OPC UA server received
    /// the event from the underlying device of another server.
    pub receive_time: DateTime,
    /// Local time (optional) is a structure containing
    /// the offset and daylightsaving flag.
    pub local_time: Option<TimeZoneDataType>,
    /// Message provides a human readable localizable text description
    /// of the event.
    pub message: LocalizedText,
    /// Severity is an indication of the urgency of the event. Values from 1 to 1000, with 1 as the lowest
    /// severity and 1000 being the highest. A value of 1000 would indicate an event of catastrophic nature.
    ///
    /// Guidance:
    ///
    /// * 801-1000 - High
    /// * 601-800 - Medium High
    /// * 401-600 - Medium
    /// * 201-400 - Medium Low
    /// * 1-200 - Low
    pub severity: u16,
    /// Condition Class Id specifies in which domain this Event is used.
    pub condition_class_id: Option<NodeId>,
    /// Condition class name specifies the name of the condition class of this event, if set.
    pub condition_class_name: Option<LocalizedText>,
    /// ConditionSubClassId specifies additional classes that apply to the Event.
    /// It is the NodeId of the corresponding subtype of BaseConditionClassType.
    pub condition_sub_class_id: Option<Vec<NodeId>>,
    /// Condition sub class name specifies the names of additional classes that apply to the event.
    pub condition_sub_class_name: Option<Vec<LocalizedText>>,
}

impl Event for BaseEventType {
    fn time(&self) -> &DateTime {
        &self.time
    }

    fn event_type_id(&self) -> &NodeId {
        &self.event_type
    }
}

impl EventField for BaseEventType {
    fn select_value(
        &self,
        namespaces: &NamespaceMap,
        attribute_id: AttributeId,
        index_range: &NumericRange,
        remaining_path: &[QualifiedName],
    ) -> EncodingResult<Decoded<Variant>> {
        if remaining_path.len() != 1 || attribute_id != AttributeId::Value {
            // Field is not from base event type.
            return Ok(DecodeScope::new(namespaces.allocation_budget()).finish(Variant::Empty));
        }
        let field = &remaining_path[0];
        if field.namespace_index != 0 {
            return Ok(DecodeScope::new(namespaces.allocation_budget()).finish(Variant::Empty));
        }
        match field.name.as_ref() {
            "EventId" => self
                .event_id
                .select_value(namespaces, attribute_id, index_range, &[]),
            "EventType" => self
                .event_type
                .select_value(namespaces, attribute_id, index_range, &[]),
            "SourceNode" => {
                self.source_node
                    .select_value(namespaces, attribute_id, index_range, &[])
            }
            "SourceName" => {
                self.source_name
                    .select_value(namespaces, attribute_id, index_range, &[])
            }
            "Time" => self
                .time
                .select_value(namespaces, attribute_id, index_range, &[]),
            "ReceiveTime" => {
                self.receive_time
                    .select_value(namespaces, attribute_id, index_range, &[])
            }
            "LocalTime" => self
                .local_time
                .select_value(namespaces, attribute_id, index_range, &[]),
            "Message" => self
                .message
                .select_value(namespaces, attribute_id, index_range, &[]),
            "Severity" => self
                .severity
                .select_value(namespaces, attribute_id, index_range, &[]),
            "ConditionClassId" => {
                self.condition_class_id
                    .select_value(namespaces, attribute_id, index_range, &[])
            }
            "ConditionClassName" => {
                self.condition_class_name
                    .select_value(namespaces, attribute_id, index_range, &[])
            }
            "ConditionSubClassId" => {
                self.condition_sub_class_id
                    .select_value(namespaces, attribute_id, index_range, &[])
            }
            "ConditionSubClassName" => self.condition_sub_class_name.select_value(
                namespaces,
                attribute_id,
                index_range,
                &[],
            ),
            _ => Ok(DecodeScope::new(namespaces.allocation_budget()).finish(Variant::Empty)),
        }
    }
}

impl BaseEventType {
    /// Create a new event with `Time` set to current time.
    pub fn new_now(
        type_id: impl Into<NodeId>,
        event_id: ByteString,
        message: impl Into<LocalizedText>,
    ) -> Self {
        let time = DateTime::now();
        Self::new(type_id, event_id, message, time)
    }

    /// Create a new event.
    pub fn new(
        type_id: impl Into<NodeId>,
        event_id: ByteString,
        message: impl Into<LocalizedText>,
        time: DateTime,
    ) -> Self {
        Self {
            event_id,
            event_type: type_id.into(),
            message: message.into(),
            time,
            receive_time: time,
            ..Default::default()
        }
    }

    /// Create a new event, resolving the event type ID.
    pub fn new_event(
        type_id: impl Into<NodeId>,
        event_id: ByteString,
        message: impl Into<LocalizedText>,
        namespaces: &NamespaceMap,
        time: DateTime,
    ) -> opcua_types::encoding::EncodingResult<Self> {
        let type_id: NodeId = type_id.into();
        if !namespaces.contains_index(type_id.namespace) {
            return Err(opcua_types::encoding::Error::new(
                opcua_types::StatusCode::BadNodeIdUnknown,
                "event type namespace is not registered",
            ));
        }
        Ok(Self::new(type_id, event_id, message, time))
    }

    /// Set the event source node.
    pub fn set_source_node(mut self, source_node: NodeId) -> Self {
        self.source_node = source_node;
        self
    }

    /// Set the event source name.
    pub fn set_source_name(mut self, source_name: UAString) -> Self {
        self.source_name = source_name;
        self
    }

    /// Set the event receive time.
    pub fn set_receive_time(mut self, receive_time: DateTime) -> Self {
        self.receive_time = receive_time;
        self
    }

    /// Set the event severity.
    pub fn set_severity(mut self, severity: u16) -> Self {
        self.severity = severity;
        self
    }
}

/// A field of an event that references a method node.
#[derive(Default, opcua_macros::EventField, Debug)]
pub struct MethodEventField {
    /// Actual method node identity.
    pub node_id: NodeId,
}

#[cfg(test)]
mod tests {
    use crate::{
        events::test_support::{attribute, body, context, literal},
        DefaultTypeTree,
    };
    use opcua_macros::{Event, EventField};
    use opcua_types::namespaces::NamespaceMap;
    use opcua_types::NodeClass;

    use crate::events::event::{BaseEventType, Event};
    use opcua_types::event_field::EventField;

    use opcua_types::event_field::PlaceholderEventField;
    use opcua_types::numeric_range::NumericRange;
    use opcua_types::{
        AttributeId, ByteString, EUInformation, KeyValuePair, LocalizedText, NodeId, ObjectTypeId,
        QualifiedName, StatusCode, UAString, Variant,
    };
    #[derive(Event)]
    #[opcua(identifier = "s=myevent", namespace = "uri:my:namespace",nodes=crate)]
    struct BasicValueEvent {
        base: BaseEventType,

        // Some primitives
        float: f32,
        double: f64,
        string: String,
        status: StatusCode,
        // Option
        int: Option<i64>,
        int2: Option<u64>,
        // Vec
        vec: Vec<i64>,
        // OptVec
        optvec: Option<Vec<i32>>,
        // Complex type with message info
        kvp: KeyValuePair,
        euinfo: EUInformation,
    }

    fn namespace_map() -> NamespaceMap {
        let mut map = NamespaceMap::try_default().expect("test namespace root admission");
        map.add_namespace("uri:my:namespace")
            .expect("valid native event namespace fixture");
        map
    }

    fn type_tree(namespaces: &NamespaceMap, id: &NodeId) -> DefaultTypeTree {
        let mut tree = DefaultTypeTree::new(namespaces.clone());
        tree.add_type_node(
            id,
            &ObjectTypeId::BaseEventType.into(),
            NodeClass::ObjectType,
        );
        tree
    }

    fn get(
        type_tree: &DefaultTypeTree,
        id: &NodeId,
        evt: &dyn Event,
        field: &str,
    ) -> opcua_types::admission::Decoded<Variant> {
        evt.select_field(
            type_tree,
            id,
            AttributeId::Value,
            &NumericRange::default(),
            &[field.into()],
        )
        .expect("admitted native event field fixture")
    }

    fn get_nested(
        type_tree: &DefaultTypeTree,
        id: &NodeId,
        evt: &dyn Event,
        fields: &[&str],
    ) -> opcua_types::admission::Decoded<Variant> {
        let fields: Vec<QualifiedName> = fields.iter().map(|f| (*f).into()).collect();
        evt.select_field(
            type_tree,
            id,
            AttributeId::Value,
            &NumericRange::default(),
            &fields,
        )
        .expect("admitted native event field fixture")
    }

    #[test]
    fn test_basic_values() {
        let namespaces = namespace_map();
        let mut evt = BasicValueEvent::new_event(
            BasicValueEvent::event_type_id(&namespaces).expect("registered event type fixture"),
            ByteString::from_base64("dGVzdA==").unwrap(),
            "Some message",
            &namespaces,
            opcua_types::DateTime::now(),
        )
        .expect("valid event construction fixture");
        evt.float = 1.0;
        evt.double = 2.0;
        evt.string = "foo".to_owned();
        evt.status = StatusCode::BadMaxAgeInvalid;
        evt.kvp = KeyValuePair {
            key: "Key".into(),
            value: 123.into(),
        };
        evt.int = None;
        evt.int2 = Some(5);
        evt.vec = vec![1, 2, 3];
        evt.optvec = Some(vec![3, 2, 1]);
        evt.euinfo = EUInformation {
            namespace_uri: "uri:my:namespace".into(),
            unit_id: 15,
            display_name: "Some unit".into(),
            description: "Some unit desc".into(),
        };
        let id =
            BasicValueEvent::event_type_id(&namespaces).expect("registered event type fixture");
        let type_tree = type_tree(&namespaces, &id);

        // Get for some other event
        assert_eq!(
            evt.select_field(
                &type_tree,
                &ObjectTypeId::ProgressEventType.into(),
                AttributeId::Value,
                &NumericRange::default(),
                &["Message".into()],
            )
            .expect("admitted native event selection")
            .as_ref(),
            &Variant::Empty
        );
        // Get a field that doesn't exist
        assert_eq!(
            evt.select_field(
                &type_tree,
                &id,
                AttributeId::Value,
                &NumericRange::default(),
                &["FooBar".into()],
            )
            .expect("admitted native event selection")
            .as_ref(),
            &Variant::Empty
        );
        // Get a child of a field without children
        assert_eq!(
            evt.select_field(
                &type_tree,
                &id,
                AttributeId::Value,
                &NumericRange::default(),
                &["Float".into(), "Child".into()],
            )
            .expect("admitted native event selection")
            .as_ref(),
            &Variant::Empty
        );
        // Get a non-value attribute
        assert_eq!(
            evt.select_field(
                &type_tree,
                &id,
                AttributeId::NodeId,
                &NumericRange::default(),
                &["Float".into()],
            )
            .expect("admitted native event selection")
            .as_ref(),
            &Variant::Empty
        );

        // Test equality for each field
        assert_eq!(
            get(&type_tree, &id, &evt, "Float").as_ref(),
            &Variant::from(1f32)
        );
        assert_eq!(
            get(&type_tree, &id, &evt, "Double").as_ref(),
            &Variant::from(2.0)
        );
        assert_eq!(
            get(&type_tree, &id, &evt, "String").as_ref(),
            &Variant::from("foo")
        );
        assert_eq!(
            get(&type_tree, &id, &evt, "Status").as_ref(),
            &Variant::from(StatusCode::BadMaxAgeInvalid)
        );
        let selected = get(&type_tree, &id, &evt, "Kvp");
        let Variant::ExtensionObject(object) = selected.as_ref() else {
            panic!("Missing admitted key/value body");
        };
        let kvp = object
            .inner_as::<KeyValuePair>()
            .expect("typed key/value fixture");
        assert_eq!(kvp.key, "Key".into());
        assert_eq!(kvp.value, 123.into());

        assert_eq!(get(&type_tree, &id, &evt, "Int").as_ref(), &Variant::Empty);
        assert_eq!(
            get(&type_tree, &id, &evt, "Int2").as_ref(),
            &Variant::from(5u64)
        );
        assert_eq!(
            get(&type_tree, &id, &evt, "Vec").as_ref(),
            &Variant::from(vec![1i64, 2i64, 3i64])
        );
        assert_eq!(
            get(&type_tree, &id, &evt, "Optvec").as_ref(),
            &Variant::from(vec![3i32, 2i32, 1i32])
        );
        let selected = get(&type_tree, &id, &evt, "Euinfo");
        let Variant::ExtensionObject(object) = selected.as_ref() else {
            panic!("Missing admitted engineering-unit body");
        };
        let euinfo = object
            .inner_as::<EUInformation>()
            .expect("typed engineering-unit fixture");
        assert_eq!(euinfo.namespace_uri.as_ref(), "uri:my:namespace");
        assert_eq!(euinfo.unit_id, 15);
        assert_eq!(euinfo.display_name, "Some unit".into());
        assert_eq!(euinfo.description, "Some unit desc".into());
    }

    #[derive(EventField, Default, Debug)]
    struct ComplexEventField {
        float: f32,
    }

    #[derive(EventField, Default, Debug)]
    struct SubComplexEventField {
        base: ComplexEventField,
        node_id: NodeId,
        #[opcua(rename = "gnirtS")]
        string: UAString,
        #[opcua(ignore)]
        data: i32,
    }

    #[derive(EventField, Default, Debug)]
    struct ComplexVariable {
        node_id: NodeId,
        value: i32,
        id: u32,
        #[opcua(placeholder)]
        extra: PlaceholderEventField<i32>,
    }

    #[derive(Event)]
    #[opcua(identifier = "s=mynestedevent", namespace = "uri:my:namespace",nodes=crate)]
    struct NestedEvent {
        base: BasicValueEvent,

        complex: ComplexEventField,
        sub_complex: SubComplexEventField,
        var: ComplexVariable,
        #[opcua(ignore)]
        ignored: i32,
        #[opcua(rename = "Fancy Name")]
        renamed: String,
        #[opcua(placeholder)]
        extra_fields: PlaceholderEventField<SubComplexEventField>,
    }

    #[test]
    fn test_nested_values() {
        let namespaces = namespace_map();
        let mut evt = NestedEvent::new_event(
            NestedEvent::event_type_id(&namespaces).expect("registered event type fixture"),
            ByteString::from_base64("dGVzdA==").unwrap(),
            "Some message",
            &namespaces,
            opcua_types::DateTime::now(),
        )
        .expect("valid event construction fixture");
        let id = NestedEvent::event_type_id(&namespaces).expect("registered event type fixture");
        let type_tree = type_tree(&namespaces, &id);
        evt.base.float = 2f32;
        evt.complex.float = 3f32;
        evt.sub_complex.base.float = 4f32;
        evt.sub_complex.string = "foo".into();
        evt.sub_complex.data = 15;
        evt.ignored = 16;
        evt.renamed = "bar".to_owned();
        evt.sub_complex.node_id = NodeId::new(0, 15);
        evt.var.node_id = NodeId::new(0, 16);
        evt.var.value = 20;

        // Get field from middle event type
        assert_eq!(
            get(&type_tree, &id, &evt, "Float").as_ref(),
            &Variant::from(2f32)
        );
        // Get from grandparent
        assert_eq!(
            get(&type_tree, &id, &evt, "Message").as_ref(),
            &Variant::from(LocalizedText::from("Some message"))
        );
        // Ignored fields should be skipped
        assert_eq!(
            get(&type_tree, &id, &evt, "Ignored").as_ref(),
            &Variant::Empty
        );
        assert_eq!(
            get_nested(&type_tree, &id, &evt, &["SubComplex", "Data"]).as_ref(),
            &Variant::Empty
        );
        // Get renamed
        assert_eq!(
            get(&type_tree, &id, &evt, "Fancy Name").as_ref(),
            &Variant::from("bar")
        );
        assert_eq!(
            get_nested(&type_tree, &id, &evt, &["SubComplex", "gnirtS"]).as_ref(),
            &Variant::from("foo")
        );
        // Get complex
        assert_eq!(
            get_nested(&type_tree, &id, &evt, &["Complex", "Float"]).as_ref(),
            &Variant::from(3f32)
        );
        assert_eq!(
            get_nested(&type_tree, &id, &evt, &["SubComplex", "Float"]).as_ref(),
            &Variant::from(4f32)
        );

        // Get node IDs
        assert_eq!(
            evt.select_field(
                &type_tree,
                &id,
                AttributeId::NodeId,
                &NumericRange::default(),
                &["SubComplex".into()],
            )
            .expect("admitted native event selection")
            .as_ref(),
            &Variant::from(NodeId::new(0, 15))
        );
        assert_eq!(
            evt.select_field(
                &type_tree,
                &id,
                AttributeId::NodeId,
                &NumericRange::default(),
                &["Var".into()],
            )
            .expect("admitted native event selection")
            .as_ref(),
            &Variant::from(NodeId::new(0, 16))
        );
        assert_eq!(
            evt.select_field(
                &type_tree,
                &id,
                AttributeId::Value,
                &NumericRange::default(),
                &["Var".into()],
            )
            .expect("admitted native event selection")
            .as_ref(),
            &Variant::from(20i32)
        );

        let name = QualifiedName::new(1, "Extra1");
        // Get from placeholders
        evt.extra_fields
            .insert_field(name.clone(), SubComplexEventField::default());
        evt.extra_fields.get_field_mut(&name).unwrap().base.float = 20f32;
        let name = QualifiedName::new(1, "Extra2");
        evt.extra_fields
            .insert_field(name.clone(), SubComplexEventField::default());
        evt.extra_fields.get_field_mut(&name).unwrap().base.float = 21f32;

        assert_eq!(
            evt.select_field(
                &type_tree,
                &id,
                AttributeId::Value,
                &NumericRange::default(),
                &[QualifiedName::new(1, "Extra1"), "Float".into()],
            )
            .expect("admitted native event selection")
            .as_ref(),
            &Variant::from(20f32)
        );
        assert_eq!(
            evt.select_field(
                &type_tree,
                &id,
                AttributeId::Value,
                &NumericRange::default(),
                &[QualifiedName::new(1, "Extra2"), "Float".into()],
            )
            .expect("admitted native event selection")
            .as_ref(),
            &Variant::from(21f32)
        );
        assert_eq!(
            evt.select_field(
                &type_tree,
                &id,
                AttributeId::Value,
                &NumericRange::default(),
                &[QualifiedName::new(1, "Extra3"), "Float".into()],
            )
            .expect("admitted native event selection")
            .as_ref(),
            &Variant::Empty
        );

        evt.var.extra.insert_field("Magic".into(), 15);
        assert_eq!(
            evt.select_field(
                &type_tree,
                &id,
                AttributeId::Value,
                &NumericRange::default(),
                &["Var".into(), "Magic".into()],
            )
            .expect("admitted native event selection")
            .as_ref(),
            &Variant::from(15)
        );
    }

    #[derive(opcua_macros::EventField)]
    struct NamespaceNested {
        field: i32,
    }
    #[derive(opcua_macros::Event)]
    #[opcua(identifier="i=3000",nodes=crate)]
    struct NamespaceParent {
        base: BaseEventType,
        shared: i32,
    }
    #[derive(opcua_macros::Event)]
    #[opcua(identifier="i=3001",nodes=crate)]
    struct NamespaceChild {
        base: NamespaceParent,
        shared: i32,
    }
    #[test]
    fn event_namespace_ordinary_field_rejects_foreign_qname(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let namespaces = namespace_map();
        let id = BasicValueEvent::event_type_id(&namespaces)?;
        let tree = type_tree(&namespaces, &id);
        let mut event = BasicValueEvent::new_event(
            id,
            ByteString::null(),
            "test",
            &namespaces,
            opcua_types::DateTime::now(),
        )?;
        event.int = Some(42);
        assert_eq!(
            event
                .select_field(
                    &tree,
                    &ObjectTypeId::BaseEventType.into(),
                    AttributeId::Value,
                    &NumericRange::default(),
                    &[QualifiedName::new(1, "Int")]
                )
                .expect("admitted native event selection")
                .as_ref(),
            &Variant::Empty
        );
        Ok(())
    }
    #[test]
    fn event_namespace_nested_field_rejects_foreign_qname() {
        let field = NamespaceNested { field: 42 };
        let namespaces = namespace_map();
        assert_eq!(
            field
                .select_value(
                    &namespaces,
                    AttributeId::Value,
                    &NumericRange::default(),
                    &[QualifiedName::new(1, "Field")]
                )
                .expect("admitted native field selection")
                .as_ref(),
            &Variant::Empty
        );
    }
    #[test]
    fn event_namespace_ancestor_restriction_uses_derived_override() {
        let namespaces = NamespaceMap::try_default().expect("test namespace root admission");
        let mut tree = type_tree(&namespaces, &NamespaceParent::event_type_id());
        tree.add_type_node(
            &NamespaceChild::event_type_id(),
            &NamespaceParent::event_type_id(),
            NodeClass::ObjectType,
        );
        let event = NamespaceChild {
            base: NamespaceParent {
                base: BaseEventType::new(
                    NamespaceChild::event_type_id(),
                    ByteString::null(),
                    "test",
                    opcua_types::DateTime::now(),
                ),
                shared: 1,
            },
            shared: 9,
        };
        assert_eq!(
            event
                .select_field(
                    &tree,
                    &NamespaceParent::event_type_id(),
                    AttributeId::Value,
                    &NumericRange::default(),
                    &["Shared".into()]
                )
                .expect("admitted native event selection")
                .as_ref(),
            &Variant::from(9i32)
        );
    }
    #[derive(Default, Debug, opcua_macros::EventField)]
    struct ExactNested {
        #[opcua(rename = "Shared", namespace = "urn:B")]
        value_b: i32,
    }
    #[derive(opcua_macros::Event)]
    #[opcua(identifier="i=500",namespace="urn:events",nodes=crate)]
    struct ExactEvent {
        base: BaseEventType,
        #[opcua(rename = "Shared", namespace = "urn:A")]
        a: i32,
        #[opcua(rename = "Shared", namespace = "urn:B")]
        b: i32,
        #[opcua(rename = "Nested", namespace = "urn:A")]
        nested: ExactNested,
        optional: Option<ExactNested>,
        values: Vec<i32>,
        #[opcua(placeholder)]
        first: PlaceholderEventField<i32>,
        #[opcua(placeholder)]
        second: PlaceholderEventField<i32>,
    }
    fn exact_map(order: &[&str]) -> Result<NamespaceMap, Box<dyn std::error::Error>> {
        let mut map = NamespaceMap::try_default().expect("test namespace root admission");
        for uri in order {
            map.add_namespace(uri)?;
        }
        Ok(map)
    }
    fn exact_event(map: &NamespaceMap) -> Result<ExactEvent, Box<dyn std::error::Error>> {
        let mut event = ExactEvent::new_event(
            ExactEvent::event_type_id(map)?,
            ByteString::from(vec![1u8]),
            "event",
            map,
            opcua_types::DateTime::now(),
        )?;
        event.a = 10;
        event.b = 20;
        event.nested.value_b = 30;
        event.optional = Some(ExactNested { value_b: 40 });
        event.values = vec![1, 2, 3];
        Ok(event)
    }
    fn index(map: &NamespaceMap, uri: &str) -> u16 {
        map.get_index(uri).expect("declared namespace fixture")
    }
    #[test]
    fn exact_uri_field_and_nested_selection_follow_original_index_order(
    ) -> Result<(), Box<dyn std::error::Error>> {
        for order in [
            ["urn:events", "urn:A", "urn:B"],
            ["urn:B", "urn:events", "urn:A"],
        ] {
            let map = exact_map(&order)?;
            let mut event = exact_event(&map)?;
            let tree = type_tree(&map, event.event_type_id());
            let read = |path: &[QualifiedName]| {
                event
                    .select_field(
                        &tree,
                        &ObjectTypeId::BaseEventType.into(),
                        AttributeId::Value,
                        &NumericRange::default(),
                        path,
                    )
                    .expect("admitted native event selection")
            };
            assert_eq!(
                read(&[QualifiedName::new(index(&map, "urn:A"), "Shared")]).as_ref(),
                &Variant::from(10i32)
            );
            assert_eq!(
                read(&[QualifiedName::new(index(&map, "urn:B"), "Shared")]).as_ref(),
                &Variant::from(20i32)
            );
            assert_eq!(read(&["Shared".into()]).as_ref(), &Variant::Empty);
            assert_eq!(
                read(&[
                    QualifiedName::new(index(&map, "urn:A"), "Nested"),
                    QualifiedName::new(index(&map, "urn:B"), "Shared")
                ])
                .as_ref(),
                &Variant::from(30i32)
            );
            assert_eq!(
                read(&[
                    QualifiedName::new(index(&map, "urn:A"), "Nested"),
                    QualifiedName::new(index(&map, "urn:A"), "Shared")
                ])
                .as_ref(),
                &Variant::Empty
            );
            assert_eq!(
                read(&[
                    "Optional".into(),
                    QualifiedName::new(index(&map, "urn:B"), "Shared")
                ])
                .as_ref(),
                &Variant::from(40i32)
            );
            let range = "1:2".parse::<NumericRange>()?;
            assert_eq!(
                event
                    .select_field(
                        &tree,
                        &ObjectTypeId::BaseEventType.into(),
                        AttributeId::Value,
                        &range,
                        &["Values".into()]
                    )
                    .expect("admitted native event selection")
                    .as_ref(),
                &Variant::from(vec![2i32, 3])
            );
            event.optional = None;
            assert_eq!(
                event
                    .select_field(
                        &tree,
                        &ObjectTypeId::BaseEventType.into(),
                        AttributeId::Value,
                        &NumericRange::default(),
                        &[
                            "Optional".into(),
                            QualifiedName::new(index(&map, "urn:B"), "Shared")
                        ]
                    )
                    .expect("admitted native event selection")
                    .as_ref(),
                &Variant::Empty
            );
        }
        Ok(())
    }
    #[test]
    fn unknown_uri_cannot_fall_back_to_zero_and_constructor_errors_are_typed(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let map = exact_map(&["urn:events"])?;
        let event = exact_event(&map)?;
        let tree = type_tree(&map, event.event_type_id());
        assert_eq!(
            event
                .select_field(
                    &tree,
                    &ObjectTypeId::BaseEventType.into(),
                    AttributeId::Value,
                    &NumericRange::default(),
                    &["Shared".into()]
                )
                .expect("admitted native event selection")
                .as_ref(),
            &Variant::Empty
        );
        assert_eq!(
            event
                .select_field(
                    &tree,
                    &ObjectTypeId::BaseEventType.into(),
                    AttributeId::Value,
                    &NumericRange::default(),
                    &[QualifiedName::new(12, "Shared")]
                )
                .expect("admitted native event selection")
                .as_ref(),
            &Variant::Empty
        );
        let empty = NamespaceMap::try_default().expect("test namespace root admission");
        assert_eq!(
            ExactEvent::event_type_id(&empty)
                .err()
                .ok_or("unknown URI accepted")?
                .status(),
            StatusCode::BadNodeIdUnknown
        );
        assert_eq!(
            ExactEvent::new_event(
                NodeId::new(0, 500),
                ByteString::null(),
                "event",
                &empty,
                opcua_types::DateTime::now()
            )
            .err()
            .ok_or("unknown constructor URI accepted")?
            .status(),
            StatusCode::BadNodeIdUnknown
        );
        Ok(())
    }
    #[test]
    fn placeholder_keys_are_qualified_and_ambiguous_local_fields_return_null(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let map = exact_map(&["urn:events", "urn:A", "urn:B"])?;
        let mut event = exact_event(&map)?;
        let tree = type_tree(&map, event.event_type_id());
        let a = QualifiedName::new(index(&map, "urn:A"), "Dynamic");
        let b = QualifiedName::new(index(&map, "urn:B"), "Dynamic");
        event.first.insert_field(a.clone(), 15);
        event.second.insert_field(b.clone(), 25);
        assert_eq!(
            event
                .select_field(
                    &tree,
                    &ObjectTypeId::BaseEventType.into(),
                    AttributeId::Value,
                    &NumericRange::default(),
                    std::slice::from_ref(&a)
                )
                .expect("admitted native event selection")
                .as_ref(),
            &Variant::from(15i32)
        );
        assert_eq!(
            event
                .select_field(
                    &tree,
                    &ObjectTypeId::BaseEventType.into(),
                    AttributeId::Value,
                    &NumericRange::default(),
                    &[b]
                )
                .expect("admitted native event selection")
                .as_ref(),
            &Variant::from(25i32)
        );
        event.second.insert_field(a.clone(), 99);
        assert_eq!(
            event
                .select_field(
                    &tree,
                    &ObjectTypeId::BaseEventType.into(),
                    AttributeId::Value,
                    &NumericRange::default(),
                    &[a]
                )
                .expect("admitted native event selection")
                .as_ref(),
            &Variant::Empty
        );
        let invalid = QualifiedName::new(index(&map, "urn:A"), "");
        event.first.insert_field(invalid.clone(), 1);
        assert_eq!(
            event
                .select_field(
                    &tree,
                    &ObjectTypeId::BaseEventType.into(),
                    AttributeId::Value,
                    &NumericRange::default(),
                    &[invalid]
                )
                .expect("admitted native event selection")
                .as_ref(),
            &Variant::Empty
        );
        Ok(())
    }
    #[derive(opcua_macros::Event)]
    #[opcua(identifier="g=09087e75-8e5e-499b-954f-f2a9603db28a",nodes=crate)]
    struct GuidIdentityEvent {
        base: BaseEventType,
    }
    #[derive(opcua_macros::Event)]
    #[opcua(identifier="b=AQID",nodes=crate)]
    struct OpaqueIdentityEvent {
        base: BaseEventType,
    }
    #[test]
    fn actual_guid_and_opaque_metadata_constructors_preserve_the_identifier_kind() {
        assert!(GuidIdentityEvent::event_type_id().is_guid());
        let opaque = OpaqueIdentityEvent::event_type_id();
        assert!(opaque.is_byte_string());
        assert_eq!(opaque, NodeId::new(0, ByteString::from(&[1u8, 2, 3][..])));
    }
    #[test]
    fn where_and_select_share_the_original_namespace_table_and_unknown_events_are_not_published(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let map = exact_map(&["urn:B", "urn:events", "urn:A"])?;
        let event = exact_event(&map)?;
        let tree = type_tree(&map, event.event_type_id());
        let encoding = context(&tree);
        let selector = |namespace| opcua_types::SimpleAttributeOperand {
            type_definition_id: ObjectTypeId::BaseEventType.into(),
            browse_path: Some(vec![QualifiedName::new(namespace, "Shared")]),
            attribute_id: AttributeId::Value as u32,
            index_range: UAString::null(),
        };
        let a = selector(index(&map, "urn:A"));
        let b = selector(index(&map, "urn:B"));
        let build = |condition: opcua_types::SimpleAttributeOperand| {
            let operand = attribute(&tree, condition);
            let literal = literal(&tree, 10i32);
            let raw = opcua_types::EventFilter {
                select_clauses: Some(vec![a.clone(), b.clone()]),
                where_clause: opcua_types::ContentFilter {
                    elements: Some(vec![opcua_types::ContentFilterElement {
                        filter_operator: opcua_types::FilterOperator::Equals,
                        filter_operands: Some(vec![(&operand).into(), (&literal).into()]),
                    }]),
                },
            };
            crate::events::validation::ParsedEventFilter::new(body(&tree, raw), &tree)
                .expect("admitted original event filter body")
                .1
                .expect("valid raw namespace event filter fixture")
        };
        let selected = build(a.clone())
            .evaluate(&event, 77, &tree, &encoding.context())
            .expect("admitted original namespace evaluation")
            .ok_or("valid exact namespace condition rejected")?;
        assert_eq!(selected.client_handle, 77);
        assert_eq!(
            selected.event_fields,
            Some(vec![Variant::from(10i32), Variant::from(20i32)])
        );
        assert!(build(selector(0))
            .evaluate(&event, 77, &tree, &encoding.context())
            .expect("admitted original namespace evaluation")
            .is_none());
        let unknown = BaseEventType::new(
            NodeId::new(99, 500),
            ByteString::from(vec![1u8]),
            "event",
            opcua_types::DateTime::now(),
        );
        assert!(build(selector(0))
            .evaluate(&unknown, 77, &tree, &encoding.context())
            .expect("admitted original namespace evaluation")
            .is_none());
        Ok(())
    }
    #[test]
    fn cyclic_runtime_type_graph_terminates_without_an_extra_visited_allocation() {
        let map = NamespaceMap::try_default().expect("test namespace root admission");
        let mut tree = type_tree(&map, &NodeId::new(0, 3000));
        tree.add_type_node(
            &NodeId::new(0, 3000),
            &NodeId::new(0, 3001),
            NodeClass::ObjectType,
        );
        tree.add_type_node(
            &NodeId::new(0, 3001),
            &NodeId::new(0, 3000),
            NodeClass::ObjectType,
        );
        assert!(!crate::TypeTree::is_subtype_of(
            &tree,
            &NodeId::new(0, 3000),
            &NodeId::new(0, 9999)
        ));
    }
}
