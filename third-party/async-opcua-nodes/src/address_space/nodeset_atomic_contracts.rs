//! Model and node/reference transactions preserve resident state on late failure.

use super::AddressSpace;
use ng_gateway_runtime::admission::ByteBudget;
use opcua_types::{
    admission::{buffer::StagedVec, DecodeScope, Decoded},
    namespaces::NamespaceMap,
    EncodingResult, LocalizedText, NodeClass, NodeId, QualifiedName, ReferenceTypeId, StatusCode,
};
use std::error::Error;
use {
    crate::import::ImportedItem, crate::import::ImportedReference, crate::node::NodeBase,
    crate::xml::NodeSet2Import, crate::Base, crate::EventNotifier, crate::NodeInsertTarget,
    crate::NodeType, crate::Object,
};

fn object(
    budget: &ByteBudget,
    id: &NodeId,
    reference: Option<&NodeId>,
) -> EncodingResult<ImportedItem> {
    let node = NodeType::try_from({
        let base = Base::new_full(
            Decoded::cloned(id, DecodeScope::new(budget))?,
            NodeClass::Object,
            Decoded::cloned(
                &QualifiedName::new(id.namespace, "Fixture"),
                DecodeScope::new(budget),
            )?,
            Decoded::cloned(&LocalizedText::from("Fixture"), DecodeScope::new(budget))?,
            None,
            None,
            None,
        )?;
        Object::new(base, EventNotifier::empty())
    }?)?;
    let scope = DecodeScope::new(budget);
    let mut references = StagedVec::new(&scope, usize::from(reference.is_some()))?;
    if let Some(target) = reference {
        references.push_with(|| {
            Ok(ImportedReference {
                target_id: Decoded::cloned(target, DecodeScope::new(budget))?,
                type_id: DecodeScope::new(budget).finish(NodeId::from(ReferenceTypeId::Organizes)),
                is_forward: true,
            })
        })?;
    }
    Ok(ImportedItem {
        node,
        references: references.finish()?,
    })
}

fn resident() -> EncodingResult<(ByteBudget, AddressSpace)> {
    let budget = ByteBudget::try_new(1024 * 1024)?;
    let mut space = AddressSpace::new(&budget);
    space.register_namespace("http://opcfoundation.org/UA/", 0)?;
    assert!(space.insert(object(&budget, &NodeId::new(0, 900001u32), None)?)?);
    Ok((budget, space))
}

#[test]
fn replacement_late_reference_refusal_preserves_original_attributes_and_graph() -> EncodingResult<()>
{
    let (budget, mut space) = resident()?;
    let original = NodeId::new(0, 900001u32);
    let invalid = NodeId::new(0, 900002u32);
    let mut ready = StagedVec::new(&DecodeScope::new(&budget), 2)?;
    ready.push_with(|| {
        let mut item = object(&budget, &original, None)?;
        if let NodeType::Object(node) = &mut item.node {
            node.set_display_name(Decoded::cloned(
                &LocalizedText::from("Replacement"),
                DecodeScope::new(&budget),
            )?)?;
        }
        Ok(item)
    })?;
    ready.push_with(|| object(&budget, &invalid, Some(&invalid)))?;
    assert!(
        matches!(space.upsert_batch(ready), Err(error) if error.status()==StatusCode::BadReferenceNotAllowed)
    );
    assert_eq!(
        space
            .find_node(&original)
            .map(|node| node.as_node().display_name()),
        Some(&LocalizedText::from("Fixture"))
    );
    assert!(!space.node_exists(&invalid));
    drop(space);
    assert_eq!(
        budget.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    Ok(())
}

#[test]
fn replacement_quota_refusal_recovers_and_preserves_existing_external_references(
) -> EncodingResult<()> {
    let (budget, mut space) = resident()?;
    let original = NodeId::new(0, 900001u32);
    let parent = NodeId::new(0, 900002u32);
    space.insert(object(&budget, &parent, Some(&original))?)?;
    let mut ready = StagedVec::new(&DecodeScope::new(&budget), 1)?;
    ready.push_with(|| object(&budget, &original, None))?;
    let pressure = budget
        .reserve(budget.limit() - budget.used_bytes())
        .expect("replacement budget pressure");
    assert!(
        matches!(space.upsert_batch(ready),Err(error) if error.status()==StatusCode::BadEncodingLimitsExceeded)
    );
    assert!(space
        .reference_graph()
        .has_reference(&parent, &original, ReferenceTypeId::Organizes));
    drop(pressure);
    let mut ready = StagedVec::new(&DecodeScope::new(&budget), 1)?;
    ready.push_with(|| {
        let mut item = object(&budget, &original, None)?;
        if let NodeType::Object(node) = &mut item.node {
            node.set_display_name(Decoded::cloned(
                &LocalizedText::from("Recovered"),
                DecodeScope::new(&budget),
            )?)?;
        }
        Ok(item)
    })?;
    space.upsert_batch(ready)?;
    assert_eq!(
        space
            .find_node(&original)
            .map(|node| node.as_node().display_name()),
        Some(&LocalizedText::from("Recovered"))
    );
    assert!(space
        .reference_graph()
        .has_reference(&parent, &original, ReferenceTypeId::Organizes));
    drop(space);
    assert_eq!(
        budget.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    Ok(())
}

#[test]
fn replacement_duplicate_identity_is_rejected_before_mutation() -> EncodingResult<()> {
    let (budget, mut space) = resident()?;
    let original = NodeId::new(0, 900001u32);
    let mut ready = StagedVec::new(&DecodeScope::new(&budget), 2)?;
    ready.fill_with(2, || object(&budget, &original, None))?;
    assert!(
        matches!(space.upsert_batch(ready),Err(error) if error.status()==StatusCode::BadNodeIdExists)
    );
    assert_eq!(
        space
            .find_node(&original)
            .map(|node| node.as_node().display_name()),
        Some(&LocalizedText::from("Fixture"))
    );
    Ok(())
}

#[test]
fn nodeset_import_atomic_late_invalid_node_keeps_existing_state() -> Result<(), Box<dyn Error>> {
    let (budget, mut space) = resident()?;
    let existing = NodeId::new(0, 900001u32);
    let mut namespaces = NamespaceMap::new(budget.clone());
    let original = namespaces.clone();
    let input = r#"<UANodeSet xmlns="http://opcfoundation.org/UA/2011/03/UANodeSet.xsd"><NamespaceUris><Uri>urn:ng-gateway:atomic-nodeset</Uri></NamespaceUris><Models><Model ModelUri="urn:ng-gateway:atomic-nodeset"/></Models>
      <UAObject NodeId="ns=1;i=1001" BrowseName="1:Valid"><DisplayName>Valid</DisplayName></UAObject>
      <UAObject NodeId="invalid-node-id" BrowseName="1:Broken"><DisplayName>Broken</DisplayName></UAObject>
    </UANodeSet>"#;
    let importer = NodeSet2Import::new_str("en", input, Vec::new())?;
    assert!(
        space.import_node_set(&importer, &mut namespaces).is_err(),
        "late malformed node was silently skipped"
    );
    assert!(space.node_exists(&existing));
    assert!(!space.node_exists(&NodeId::new(1, 1001u32)));
    assert!(space
        .namespace_index("urn:ng-gateway:atomic-nodeset")
        .is_none());
    assert_eq!(namespaces.len(), original.len());
    assert!(namespaces.preserves_indices_of(&original));
    Ok(())
}

#[test]
fn resident_batch_late_reference_error_preserves_all_nodes_edges_and_namespaces(
) -> EncodingResult<()> {
    let (budget, mut space) = resident()?;
    let original_bytes = budget.used_bytes();
    let original = NodeId::new(0, 900001u32);
    let first = NodeId::new(1, 1001u32);
    let second = NodeId::new(1, 1002u32);
    let scope = DecodeScope::new(&budget);
    let mut items = StagedVec::new(&scope, 2)?;
    items.push_with(|| object(&budget, &first, Some(&original)))?;
    items.push_with(|| object(&budget, &second, Some(&second)))?;
    let ownership = space.namespaces().registered(&[(1, "urn:pending")])?;
    assert!(
        matches!(space.insert_batch(items,ownership),Err(error) if error.status()==StatusCode::BadReferenceNotAllowed)
    );
    assert!(space.node_exists(&original));
    assert!(!space.node_exists(&first) && !space.node_exists(&second));
    assert!(!space
        .reference_graph()
        .has_reference(&first, &original, ReferenceTypeId::Organizes));
    assert!(space.namespace_index("urn:pending").is_none());
    assert_eq!(budget.used_bytes(), original_bytes);
    drop(space);
    assert_eq!(
        budget.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    Ok(())
}

#[test]
fn resident_batch_quota_refusal_recovers_without_rebinding_old_namespace() -> EncodingResult<()> {
    let (budget, mut space) = resident()?;
    let id = NodeId::new(1, 1001u32);
    let ownership = space.namespaces().registered(&[(1, "urn:pending")])?;
    let scope = DecodeScope::new(&budget);
    let mut items = StagedVec::new(&scope, 1)?;
    items.push_with(|| object(&budget, &id, None))?;
    let held = budget.used_bytes();
    let pressure = budget.reserve(budget.limit() - held).ok_or_else(|| {
        opcua_types::Error::new(
            StatusCode::BadInternalError,
            "Cannot occupy resident test budget",
        )
    })?;
    assert!(
        matches!(space.insert_batch(items,ownership.clone()),Err(error) if error.status()==StatusCode::BadEncodingLimitsExceeded)
    );
    assert!(!space.node_exists(&id));
    assert!(space.namespace_index("urn:pending").is_none());
    assert_eq!(
        space.namespace_index("http://opcfoundation.org/UA/"),
        Some(0)
    );
    drop(pressure);
    let mut items = StagedVec::new(&scope, 1)?;
    items.push_with(|| object(&budget, &id, None))?;
    assert_eq!(space.insert_batch(items, ownership)?, 1);
    assert!(space.node_exists(&id));
    assert_eq!(space.namespace_index("urn:pending"), Some(1));
    drop(space);
    assert_eq!(
        budget.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    Ok(())
}

#[test]
fn resident_batch_rejects_foreign_payload_owner_before_publication() -> EncodingResult<()> {
    let (budget, mut space) = resident()?;
    let other = {
        let root = ByteBudget::control_bytes().expect("test root layout");
        ByteBudget::try_new(root.checked_add(4096).expect("test quota total"))
            .expect("test budget admission")
    };
    let id = NodeId::new(0, 900002u32);
    let scope = DecodeScope::new(&budget);
    let mut items = StagedVec::new(&scope, 1)?;
    items.push_with(|| object(&other, &id, None))?;
    assert!(
        matches!(space.insert_batch(items,space.namespaces().clone()),Err(error) if error.status()==StatusCode::BadInvalidArgument)
    );
    assert!(!space.node_exists(&id));
    assert_eq!(
        other.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    Ok(())
}
