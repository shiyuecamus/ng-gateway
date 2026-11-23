use super::*;
use crate::ContextOwned;
use ng_gateway_runtime::admission::ByteBudget;

#[test]
fn namespace_array_validation_owns_native_type_rank_and_identity() -> crate::EncodingResult<()> {
    let uris = vec![
        UAString::from("http://opcfoundation.org/UA/"),
        UAString::from("urn:factory"),
    ];
    let valid = Array::from(uris.clone());
    let root211 = ByteBudget::control_bytes().expect("test root layout");
    let budget = ByteBudget::try_new(
        root211
            .checked_add(16 * 1024 * 1024)
            .expect("test quota total"),
    )
    .expect("test budget admission");
    let map = NamespaceMap::from_array(&valid, &budget)?;
    assert_eq!(map.get_index("urn:factory"), Some(1));
    let invalid = [
        Array::from(Vec::<UAString>::new()),
        Array::from(vec![1_u32]),
        Array::from(vec![UAString::null()]),
        Array::from(vec![UAString::from("")]),
        Array::from(vec![UAString::from("urn:wrong-zero")]),
        Array::from(vec![uris[0].clone(), uris[0].clone()]),
        Array::try_from((Values::from(uris), vec![1, 2])).map_err(crate::Error::encoding)?,
    ];
    for array in invalid {
        assert!(NamespaceMap::from_array(&array, &budget).is_err());
    }
    let maximum = std::iter::once(UAString::from("http://opcfoundation.org/UA/"))
        .chain((1..=u16::MAX).map(|index| UAString::from(format!("urn:namespace:{index}"))))
        .collect::<Vec<_>>();
    let map = NamespaceMap::from_uris(maximum.as_slice(), &budget)?;
    assert_eq!(map.get_index("urn:namespace:65535"), Some(u16::MAX));
    let mut excessive = maximum;
    excessive.push(UAString::from("urn:namespace:65536"));
    assert!(NamespaceMap::from_uris(excessive.as_slice(), &budget).is_err());
    Ok(())
}

/// Exercise the same raw construction/publication currently used by native session caches.
fn install_namespace_fixture(
    context: &mut ContextOwned,
    values: &[UAString],
) -> crate::EncodingResult<()> {
    let snapshot = NamespaceMap::from_uris(values, context.allocation_budget())?;
    context.set_namespaces(snapshot)
}

/// A zero aggregate domain must reject variable namespace backing before cache publication.
#[test]
fn native_namespace_cache_zero_quota_refuses_before_retaining_a_table() -> crate::EncodingResult<()>
{
    let root212 = ByteBudget::control_bytes().expect("test root layout");
    let budget = ByteBudget::try_new(root212.checked_add(0).expect("test quota total"))
        .expect("test budget admission");
    let mut context = ContextOwned::new_default(
        crate::namespaces::NamespaceMap::new(budget.clone()),
        Default::default(),
    );
    let values = [
        UAString::from("http://opcfoundation.org/UA/"),
        UAString::from(format!("urn:namespace-cache:{}", "x".repeat(20000))),
    ];
    let result = install_namespace_fixture(&mut context, &values);
    assert!(
        result.is_err(),
        "a namespace cache must not bypass its original zero-byte domain"
    );
    assert_eq!(budget.used_bytes(), root212);
    Ok(())
}

/// A cache observer retains the original variable allocation credit after its context retires.
#[test]
fn native_namespace_cache_last_observer_keeps_original_credit() -> crate::EncodingResult<()> {
    let root213 = ByteBudget::control_bytes().expect("test root layout");
    let budget = ByteBudget::try_new(root213.checked_add(1024 * 1024).expect("test quota total"))
        .expect("test budget admission");
    let mut context = ContextOwned::new_default(
        crate::namespaces::NamespaceMap::new(budget.clone()),
        Default::default(),
    );
    let uri = format!("urn:namespace-cache:{}", "x".repeat(20000));
    let values = [
        UAString::from("http://opcfoundation.org/UA/"),
        UAString::from(uri.as_str()),
    ];
    install_namespace_fixture(&mut context, &values)?;
    let observer = context.namespaces().clone();
    assert_eq!(observer.get_index(&uri), Some(1));
    drop(context);
    assert!(
        budget.used_bytes() >= uri.len() + root213,
        "a live namespace observer must retain its original variable backing charge"
    );
    drop(observer);
    assert_eq!(budget.used_bytes(), root213);
    Ok(())
}

/// Full-domain replacement refuses atomically and recovers without invalidating an old observer.
#[test]
fn native_namespace_cache_replacement_refusal_preserves_the_old_map_and_recovers(
) -> crate::EncodingResult<()> {
    let root214 = ByteBudget::control_bytes().expect("test root layout");
    let budget = ByteBudget::try_new(root214.checked_add(1024 * 1024).expect("test quota total"))
        .expect("test budget admission");
    let mut context = ContextOwned::new_default(
        crate::namespaces::NamespaceMap::new(budget.clone()),
        Default::default(),
    );
    let first = [
        UAString::from("http://opcfoundation.org/UA/"),
        UAString::from("urn:namespace-cache:first"),
    ];
    let second = [
        UAString::from("http://opcfoundation.org/UA/"),
        UAString::from("urn:namespace-cache:second"),
    ];
    install_namespace_fixture(&mut context, &first)?;
    let old_observer = context.namespaces().clone();
    let occupied = budget
        .reserve(budget.limit() - budget.used_bytes())
        .ok_or_else(|| crate::Error::encoding("failed to fill namespace test domain"))?;
    let result = install_namespace_fixture(&mut context, &second);
    assert!(
        result.is_err(),
        "a full original domain must refuse a new namespace owner"
    );
    assert_eq!(
        context.namespaces().get_index("urn:namespace-cache:first"),
        Some(1)
    );
    assert_eq!(
        context.namespaces().get_index("urn:namespace-cache:second"),
        None
    );
    assert_eq!(budget.used_bytes(), budget.limit());
    drop(occupied);
    install_namespace_fixture(&mut context, &second)?;
    assert_eq!(
        context.namespaces().get_index("urn:namespace-cache:second"),
        Some(1)
    );
    assert_eq!(old_observer.get_index("urn:namespace-cache:first"), Some(1));
    drop(context);
    assert!(
        budget.used_bytes() > ByteBudget::control_bytes().expect("root layout"),
        "the old observer still owns admitted storage"
    );
    drop(old_observer);
    assert_eq!(
        budget.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    Ok(())
}

/// Shared snapshots retain one allocation and copy on mutation without changing earlier observers.
#[test]
fn native_namespace_cache_shared_clone_and_mutation_preserve_snapshot_ownership(
) -> crate::EncodingResult<()> {
    let root215 = ByteBudget::control_bytes().expect("test root layout");
    let budget = ByteBudget::try_new(root215.checked_add(65536).expect("test quota total"))
        .expect("test budget admission");
    let values = [UAString::from(BASE_URI), UAString::from("urn:original")];
    let mut map = NamespaceMap::from_uris(&values, &budget)?;
    let before = budget.used_bytes();
    let observer = map.clone();
    assert_eq!(budget.used_bytes(), before);
    let first = map
        .iter()
        .find(|entry| entry.0 == "urn:original")
        .expect("fixture URI")
        .0
        .as_ptr();
    let second = observer
        .iter()
        .find(|entry| entry.0 == "urn:original")
        .expect("fixture URI")
        .0
        .as_ptr();
    assert_eq!(first, second);
    assert_eq!(map.add_namespace("urn:new")?, 2);
    assert_eq!(observer.get_index("urn:new"), None);
    assert_eq!(observer.get_index("urn:original"), Some(1));
    assert!(budget.used_bytes() > before);
    drop(map);
    assert_eq!(budget.used_bytes(), before);
    drop(observer);
    assert_eq!(
        budget.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    Ok(())
}

/// Unique mutation refuses a missing data-slot byte before publishing its URI.
#[test]
fn native_namespace_cache_data_slot_refuses_without_mutation_then_recovers(
) -> crate::EncodingResult<()> {
    let root216 = ByteBudget::control_bytes().expect("test root layout");
    let budget = ByteBudget::try_new(root216.checked_add(65536).expect("test quota total"))
        .expect("test budget admission");
    let mut map = NamespaceMap::new(budget.clone());
    for uri in ["urn:a", "urn:b", "urn:c"] {
        map.add_namespace(uri)?;
    }
    let growth = std::mem::size_of::<(String, u16)>() + "urn:d".len();
    let final_growth = growth - 1;
    let before = budget.used_bytes();
    let occupied = budget
        .reserve(budget.limit() - before - final_growth)
        .ok_or_else(|| Error::encoding("quota fill failed"))?;
    let held = budget.used_bytes();
    assert!(
        matches!(map.add_namespace("urn:d"), Err(error) if error.status() == StatusCode::BadEncodingLimitsExceeded)
    );
    assert_eq!(map.get_index("urn:d"), None);
    assert_eq!(map.get_index("urn:a"), Some(1));
    assert_eq!(budget.used_bytes(), held);
    drop(occupied);
    assert_eq!(map.add_namespace("urn:d")?, 4);
    assert_eq!(budget.used_bytes(), before + growth);
    drop(map);
    assert_eq!(
        budget.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    Ok(())
}

/// Explicit user-visible indexes are preserved, conflicts refuse, and UInt16 exhaustion never wraps.
#[test]
fn native_namespace_cache_sparse_indexes_conflicts_and_exhaustion_are_exact(
) -> crate::EncodingResult<()> {
    let root217 = ByteBudget::control_bytes().expect("test root layout");
    let budget = ByteBudget::try_new(root217.checked_add(65536).expect("test quota total"))
        .expect("test budget admission");
    let mut map = NamespaceMap::new(budget.clone());
    map.insert("urn:visible", 42)?;
    map.insert("urn:last", u16::MAX)?;
    assert_eq!(map.get_index(BASE_URI), Some(0));
    assert_eq!(map.get_index("urn:visible"), Some(42));
    assert_eq!(map.get_index("urn:last"), Some(u16::MAX));
    let before = budget.used_bytes();
    assert!(
        matches!(map.insert("urn:conflict", 42), Err(error) if error.status() == StatusCode::BadInvalidArgument)
    );
    assert!(
        matches!(map.insert("urn:visible", 41), Err(error) if error.status() == StatusCode::BadInvalidArgument)
    );
    assert!(
        matches!(map.add_namespace("urn:overflow"), Err(error) if error.status() == StatusCode::BadOutOfRange)
    );
    assert_eq!(budget.used_bytes(), before);
    drop(map);
    assert_eq!(budget.used_bytes(), root217);
    Ok(())
}

/// A numerically equivalent foreign pool cannot replace the context's original domain.
#[test]
fn native_namespace_cache_foreign_domain_refuses_and_retires_unpublished_storage(
) -> crate::EncodingResult<()> {
    let root218 = ByteBudget::control_bytes().expect("test root layout");
    let original = ByteBudget::try_new(root218.checked_add(65536).expect("test quota total"))
        .expect("test budget admission");
    let root219 = ByteBudget::control_bytes().expect("test root layout");
    let foreign = ByteBudget::try_new(root219.checked_add(65536).expect("test quota total"))
        .expect("test budget admission");
    let mut context =
        ContextOwned::new_default(NamespaceMap::new(original.clone()), Default::default());
    let map = NamespaceMap::from_uris(
        &[UAString::from(BASE_URI), UAString::from("urn:foreign")],
        &foreign,
    )?;
    assert!(foreign.used_bytes() > root219);
    assert!(
        matches!(context.set_namespaces(map), Err(error) if error.status() == StatusCode::BadInvalidArgument)
    );
    assert_eq!(context.namespaces().get_index("urn:foreign"), None);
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

/// A failed NodeSet registration retains only its actual slot backing until its mapper retires.
#[test]
fn native_namespace_cache_nodeset_remap_refusal_keeps_actual_slot_owner(
) -> crate::EncodingResult<()> {
    let root220 = ByteBudget::control_bytes().expect("test root layout");
    let budget = ByteBudget::try_new(root220.checked_add(8).expect("test quota total"))
        .expect("test budget admission");
    let mut namespaces = NamespaceMap::new(budget.clone());
    let mut mapper = super::mapper::NodeSetNamespaceMapper::new(&mut namespaces);
    assert!(
        matches!(mapper.add_namespace("urn:too-large", 1), Err(error) if error.status() == StatusCode::BadEncodingLimitsExceeded)
    );
    assert_eq!(mapper.namespaces().get_index("urn:too-large"), None);
    assert_eq!(
        budget.used_bytes(),
        8 + ByteBudget::control_bytes().expect("root layout")
    );
    drop(mapper);
    assert_eq!(
        budget.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    let mut mapper = super::mapper::NodeSetNamespaceMapper::new(&mut namespaces);
    mapper.add_namespace(BASE_URI, 0)?;
    assert_eq!(
        mapper
            .get_index(0)
            .map_err(|_| Error::encoding("lost standard mapping"))?,
        0
    );
    assert!(mapper.get_index(1).is_err());
    assert_eq!(
        budget.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    Ok(())
}

/// Snapshot payloads and exact namespace identities remain owned across count boundaries.
#[test]
fn native_namespace_cache_payload_and_indexes_remain_owned_across_count_boundaries(
) -> crate::EncodingResult<()> {
    let root221 = ByteBudget::control_bytes().expect("test root layout");
    let budget = ByteBudget::try_new(
        root221
            .checked_add(32 * 1024 * 1024)
            .expect("test quota total"),
    )
    .expect("test budget admission");
    for count in [
        1usize, 2, 3, 4, 7, 8, 14, 15, 16, 28, 29, 64, 127, 128, 1024, 4096, 65535,
    ] {
        let mut values = Vec::with_capacity(count + 1);
        values.push(UAString::from(BASE_URI));
        values.extend((0..count).map(|index| UAString::from(format!("urn:planned:{index}"))));
        let map = NamespaceMap::from_uris(&values, &budget)?;
        let data = map
            .data()
            .ok_or_else(|| Error::encoding("missing allocation fixture"))?;
        let table = std::mem::size_of::<(String, u16)>() * count;
        let owner = std::mem::size_of::<NamespaceData>();
        assert_eq!(map.get_index(BASE_URI), Some(0));
        assert_eq!(
            map.get_index(&format!("urn:planned:{}", count - 1)),
            Some(count as u16)
        );
        let strings: usize = data.entries.keys().map(String::capacity).sum();
        assert_eq!(
            budget.used_bytes(),
            owner + table + strings + ByteBudget::control_bytes().expect("root layout")
        );
        drop(map);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
    }
    Ok(())
}

/// NodeSet remaps preserve original sparse indexes in both XML resolution directions.
#[test]
fn native_namespace_cache_nodeset_remap_preserves_nonidentity_bidirectional_indexes(
) -> crate::EncodingResult<()> {
    let root222 = ByteBudget::control_bytes().expect("test root layout");
    let budget = ByteBudget::try_new(root222.checked_add(65536).expect("test quota total"))
        .expect("test budget admission");
    let mut namespaces = NamespaceMap::new(budget.clone());
    namespaces.insert("urn:existing", 42)?;
    let mut mapper = super::mapper::NodeSetNamespaceMapper::new(&mut namespaces);
    mapper.add_namespace("urn:new", 9)?;
    mapper.add_namespace("urn:existing", 2)?;
    let allocated = budget.used_bytes();
    assert!(mapper.add_namespace("urn:existing", 9).is_err());
    assert_eq!(budget.used_bytes(), allocated);
    let loaders = crate::TypeLoaderCollection::new_empty();
    {
        let mut context = crate::Context::new(
            mapper.namespaces(),
            &loaders,
            crate::DecodingOptions::default(),
        );
        context.set_index_map(mapper.index_map());
        assert_eq!(
            context
                .resolve_namespace_index(2)
                .map_err(|_| Error::encoding("lost old index"))?,
            42
        );
        assert_eq!(
            context
                .resolve_namespace_index(9)
                .map_err(|_| Error::encoding("lost new index"))?,
            43
        );
        assert_eq!(
            context
                .resolve_namespace_index_inverse(43)
                .map_err(|_| Error::encoding("lost inverse index"))?,
            9
        );
        assert!(context.resolve_namespace_index(8).is_err());
    }
    drop(loaders);
    drop(mapper);
    assert_eq!(namespaces.get_index("urn:new"), Some(43));
    drop(namespaces);
    assert_eq!(
        budget.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    Ok(())
}
