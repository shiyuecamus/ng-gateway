//! Native cache admission, immutable observer and malformed-schema regressions.

use super::*;
use crate::{custom::DynamicStructure, DataTypeId, StructureDefinition};

/// Build one real admitted structure through the canonical definition factory.
fn schema(parents: &ParentIds, id: &NodeId, encoding: u32) -> Result<StructTypeInfo, Error> {
    let info = crate::fixtures::structure_info(
        &(StructureDefinition {
            default_encoding_id: NodeId::new(2, encoding),
            base_data_type: DataTypeId::Structure.into(),
            structure_type: StructureType::Structure,
            fields: Some(vec![StructureField {
                name: "Value".into(),
                data_type: DataTypeId::Int32.into(),
                value_rank: -1,
                ..Default::default()
            }]),
        }),
        "Fixture",
        Some(EncodingIds {
            binary_id: NodeId::new(2, encoding),
            xml_id: NodeId::null(),
            json_id: NodeId::null(),
        }),
        false,
        id,
        parents,
    )?;
    match info {
        TypeInfo::Struct(info) => Ok(info),
        _ => Err(Error::new(
            StatusCode::BadInternalError,
            "Fixture was not a structure",
        )),
    }
}

/// Construct one immutable snapshot without an unguarded Arc or compatibility constructor.
fn tree(budget: &ByteBudget, id: &NodeId, encoding: u32) -> Result<DataTypeTree, Error> {
    let parents = ParentIds::new(budget).add_type(id, &DataTypeId::Structure.into())?;
    let info = schema(&parents, id, encoding)?;
    TypeTreeBuilder::new(parents).add_type(id, info)?.finish()
}

/// A zero domain refuses field/index/owner allocation before metadata can be published.
#[test]
fn native_type_cache_zero_domain_refuses_metadata() {
    let root195 = ByteBudget::control_bytes().expect("test root layout");
    let budget = ByteBudget::try_new(root195.checked_add(0).expect("test quota total"))
        .expect("test budget admission");
    let parents = ParentIds::new(&budget);
    assert!(
        matches!(schema(&parents,&NodeId::new(2,100u32),500),Err(error)
        if error.status()==StatusCode::BadEncodingLimitsExceeded)
    );
    drop(parents);
    assert_eq!(budget.used_bytes(), root195);
}

/// A borrowed-and-cloned structure handle retains its own actual variable backing after tree retirement.
#[test]
fn native_type_cache_structure_observer_retains_credit_after_tree_drops() -> Result<(), Error> {
    let root196 = ByteBudget::control_bytes().expect("test root layout");
    let budget = ByteBudget::try_new(root196.checked_add(1024 * 1024).expect("test quota total"))
        .expect("test budget admission");
    let id = NodeId::new(2, "T".repeat(20_000));
    let tree = tree(&budget, &id, 500)?;
    let observer = tree
        .get_struct_type(&id)
        .ok_or_else(|| Error::new(StatusCode::BadInternalError, "Missing fixture metadata"))?
        .clone();
    drop(tree);
    assert_eq!(observer.fields.len(), 1);
    assert!(
        budget.used_bytes() >= 20_000 + ByteBudget::control_bytes().expect("root layout"),
        "Last metadata observer lost its original variable-field credit"
    );
    assert!(
        budget.used_bytes() < 40_000 + ByteBudget::control_bytes().expect("root layout"),
        "Retired tree lookup keys still occupied the metadata observer's credit"
    );
    drop(observer);
    assert_eq!(
        budget.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    Ok(())
}

/// Dynamic values independently retain both the immutable snapshot and concrete metadata owners.
#[test]
fn native_type_cache_dynamic_value_retains_snapshot_until_last_drop() -> Result<(), Error> {
    let root197 = ByteBudget::control_bytes().expect("test root layout");
    let budget = ByteBudget::try_new(root197.checked_add(1024 * 1024).expect("test quota total"))
        .expect("test budget admission");
    let id = NodeId::new(2, "T".repeat(20_000));
    let tree = tree(&budget, &id, 500)?;
    let info = tree
        .get_struct_type(&id)
        .ok_or_else(|| Error::new(StatusCode::BadInternalError, "Missing fixture metadata"))?
        .clone();
    let value = DynamicStructure::new_struct(info, tree.clone(), vec![Variant::Int32(7)])?;
    drop(tree);
    assert_eq!(value.values(), [Variant::Int32(7)]);
    assert!(budget.used_bytes() >= 20_000 + ByteBudget::control_bytes().expect("root layout"));
    drop(value);
    assert_eq!(
        budget.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    Ok(())
}

/// Parent cycles are bounded during queries and fail before an immutable cache can be published.
#[test]
fn native_type_cache_parent_cycle_never_publishes() -> Result<(), Error> {
    let root198 = ByteBudget::control_bytes().expect("test root layout");
    let budget = ByteBudget::try_new(root198.checked_add(1024 * 1024).expect("test quota total"))
        .expect("test budget admission");
    let a = NodeId::new(2, 100u32);
    let b = NodeId::new(2, 101u32);
    let parents = ParentIds::new(&budget).add_type(&a, &b)?.add_type(&b, &a)?;
    assert!(parents.get_builtin_type(&a).is_none());
    assert!(parents.get_data_type_variant(&a).is_none());
    assert!(
        matches!(TypeTreeBuilder::new(parents).finish(),Err(error) if error.status()==StatusCode::BadDecodingError)
    );
    assert_eq!(budget.used_bytes(), root198);
    Ok(())
}

/// Failed insertion consumes unfinished foreign-domain state without retiring an external observer's metadata.
#[test]
fn native_type_cache_foreign_metadata_is_rejected() -> Result<(), Error> {
    let root199 = ByteBudget::control_bytes().expect("test root layout");
    let original = ByteBudget::try_new(root199.checked_add(1024 * 1024).expect("test quota total"))
        .expect("test budget admission");
    let root200 = ByteBudget::control_bytes().expect("test root layout");
    let foreign = ByteBudget::try_new(root200.checked_add(1024 * 1024).expect("test quota total"))
        .expect("test budget admission");
    let id = NodeId::new(2, 100u32);
    let parents = ParentIds::new(&original);
    let info = schema(&parents, &id, 500)?;
    drop(parents);
    let result = TypeTreeBuilder::new(ParentIds::new(&foreign)).add_type(&id, info.clone());
    assert!(matches!(result,Err(error) if error.status()==StatusCode::BadInvalidArgument));
    assert_eq!(
        foreign.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    assert!(original.used_bytes() > ByteBudget::control_bytes().expect("root layout"));
    drop(info);
    assert_eq!(original.used_bytes(), root200);
    Ok(())
}

/// Encoding identities are unambiguous and a protocol null never selects an arbitrary cached type.
#[test]
fn native_type_cache_null_and_conflicting_encodings_are_not_registered() -> Result<(), Error> {
    let root201 = ByteBudget::control_bytes().expect("test root layout");
    let budget = ByteBudget::try_new(root201.checked_add(1024 * 1024).expect("test quota total"))
        .expect("test budget admission");
    let a = NodeId::new(2, 100u32);
    let b = NodeId::new(2, 200u32);
    let parents = ParentIds::new(&budget);
    let first = schema(&parents, &a, 500)?;
    let second = schema(&parents, &b, 500)?;
    let builder = TypeTreeBuilder::new(parents).add_type(&a, first)?;
    assert!(
        matches!(builder.add_type(&b,second),Err(error) if error.status()==StatusCode::BadDecodingError)
    );
    assert_eq!(budget.used_bytes(), root201);
    let tree = tree(&budget, &a, 500)?;
    assert!(tree.get_struct_type_for_encoding(&NodeId::null()).is_none());
    assert!(tree
        .get_struct_type_for_encoding(&NodeId::new(2, 500u32))
        .is_some());
    drop(tree);
    assert_eq!(
        budget.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    Ok(())
}

/// Exact snapshot membership prevents a same-ID schema from a different publication being mixed into a value.
#[test]
fn native_type_cache_dynamic_value_rejects_foreign_snapshot() -> Result<(), Error> {
    let root202 = ByteBudget::control_bytes().expect("test root layout");
    let budget = ByteBudget::try_new(root202.checked_add(1024 * 1024).expect("test quota total"))
        .expect("test budget admission");
    let id = NodeId::new(2, 100u32);
    let first = tree(&budget, &id, 500)?;
    let second = tree(&budget, &id, 500)?;
    let info = first
        .get_struct_type(&id)
        .ok_or_else(|| Error::new(StatusCode::BadInternalError, "Missing metadata"))?
        .clone();
    assert!(
        matches!(DynamicStructure::new_struct(info,second,vec![Variant::Int32(7)]),Err(error)
        if error.status()==StatusCode::BadInvalidArgument)
    );
    drop(first);
    assert_eq!(
        budget.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    Ok(())
}

/// Structure field identity follows the native uniqueness, character and length requirements.
#[test]
fn native_type_cache_invalid_field_names_fail_closed() -> Result<(), Error> {
    let root203 = ByteBudget::control_bytes().expect("test root layout");
    let budget = ByteBudget::try_new(root203.checked_add(1024 * 1024).expect("test quota total"))
        .expect("test budget admission");
    let parents = ParentIds::new(&budget);
    for names in [
        vec!["Value".to_owned(), "Value".to_owned()],
        vec!["\u{1}".to_owned()],
        vec!["x".repeat(513)],
    ] {
        let fields = names
            .into_iter()
            .map(|name| StructureField {
                name: name.into(),
                data_type: DataTypeId::Int32.into(),
                value_rank: -1,
                ..Default::default()
            })
            .collect();
        let result = crate::fixtures::structure_info(
            &(StructureDefinition {
                base_data_type: DataTypeId::Structure.into(),
                fields: Some(fields),
                ..Default::default()
            }),
            "Fixture",
            Some(EncodingIds::default()),
            false,
            &NodeId::new(2, 100u32),
            &parents,
        );
        assert!(matches!(result,Err(error) if error.status()==StatusCode::BadDecodingError));
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
    }
    drop(parents);
    assert_eq!(
        budget.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    Ok(())
}
