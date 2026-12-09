use ng_gateway_models::key::{PointKey, SnapshotScope};
use ng_gateway_sdk::{
    admission::ByteBudget,
    collection::plan::{CollectionPlan, CollectionPointSpec},
    error::DriverError,
    southward::types::DataPointType,
};

use std::{error::Error, num::NonZeroU32, sync::Arc};

/// Deliberately unsorted configuration must yield stable host coverage.
fn points() -> [CollectionPointSpec<'static>; 2] {
    [
        CollectionPointSpec {
            device_id: 10,
            point_id: 8,
            key: PointKey::new(1, NonZeroU32::MIN),
            scope: SnapshotScope::ClientAttribute,
            point_key: "second",
            kind: DataPointType::Attribute,
        },
        CollectionPointSpec {
            device_id: 10,
            point_id: 7,
            key: PointKey::new(0, NonZeroU32::MIN),
            scope: SnapshotScope::Telemetry,
            point_key: "first",
            kind: DataPointType::Telemetry,
        },
    ]
}

#[test]
fn metadata_has_one_shared_owner_and_recovers_at_the_exact_domain_limit(
) -> Result<(), Box<dyn Error>> {
    let root66 = ByteBudget::control_bytes().expect("test root layout");
    let sizing = ByteBudget::try_new(root66.checked_add(8192).expect("test quota total"))
        .expect("test budget admission");
    let plan = CollectionPlan::new(points().into_iter(), sizing.clone())?;
    let bytes = plan.retained_bytes();
    assert_eq!(
        sizing.used_bytes(),
        bytes + ByteBudget::control_bytes().expect("root layout")
    );
    assert!(bytes > 0);
    drop(plan);
    assert_eq!(
        sizing.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );

    let root67 = ByteBudget::control_bytes().expect("test root layout");

    let budget = ByteBudget::try_new(root67.checked_add(bytes).expect("test quota total"))
        .expect("test budget admission");
    let plan = CollectionPlan::new(points().into_iter(), budget.clone())?;
    assert_eq!(
        plan.points()
            .iter()
            .map(|point| point.point_id)
            .collect::<Vec<_>>(),
        [7, 8]
    );
    assert_eq!(plan.points()[0].point_key.as_ref(), "first");
    assert_eq!(plan.points()[1].kind, DataPointType::Attribute);
    let queued = Arc::clone(&plan);
    assert_eq!(
        budget.used_bytes(),
        bytes + ByteBudget::control_bytes().expect("root layout")
    );
    assert!(matches!(
        CollectionPlan::new(points().into_iter(), budget.clone()),
        Err(DriverError::ResourceExhausted { .. })
    ));
    assert_eq!(
        budget.used_bytes(),
        bytes + ByteBudget::control_bytes().expect("root layout")
    );
    drop(plan);
    assert_eq!(
        budget.used_bytes(),
        bytes + ByteBudget::control_bytes().expect("root layout")
    );
    drop(queued);
    assert_eq!(
        budget.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    let recovered = CollectionPlan::new(points().into_iter(), budget.clone())?;
    assert_eq!(
        budget.used_bytes(),
        bytes + ByteBudget::control_bytes().expect("root layout")
    );
    drop(recovered);
    assert_eq!(
        budget.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    Ok(())
}

#[test]
fn invalid_or_duplicate_identities_never_retain_metadata_credit() -> Result<(), Box<dyn Error>> {
    for (device_id, point_id) in [(0, 7), (10, 0), (10, 8)] {
        let root68 = ByteBudget::control_bytes().expect("test root layout");
        let budget = ByteBudget::try_new(root68.checked_add(8192).expect("test quota total"))
            .expect("test budget admission");
        let mut configured = points();
        configured[1].device_id = device_id;
        configured[1].point_id = point_id;
        assert!(matches!(
            CollectionPlan::new(configured.into_iter(), budget.clone()),
            Err(DriverError::ValidationError(_))
        ));
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
    }
    Ok(())
}

#[test]
fn dense_and_sparse_point_lookups_preserve_original_order() -> Result<(), Box<dyn Error>> {
    let budget = ByteBudget::try_new(64 * 1024)?;
    for ids in [&[7, 8, 9][..], &[7, 9, i32::MAX][..], &[][..]] {
        let plan = CollectionPlan::new(
            ids.iter()
                .rev()
                .enumerate()
                .map(|(slot, &id)| CollectionPointSpec {
                    device_id: 1,
                    point_id: id,
                    key: PointKey::new(slot as u32, NonZeroU32::MIN),
                    scope: SnapshotScope::Telemetry,
                    point_key: "x",
                    kind: DataPointType::Telemetry,
                }),
            budget.clone(),
        )?;
        for id in [i32::MIN, -1, 0, 6, 7, 8, 9, 10, i32::MAX - 1, i32::MAX] {
            assert_eq!(
                plan.point_index(id),
                ids.iter().position(|&value| value == id)
            );
        }
    }
    Ok(())
}
