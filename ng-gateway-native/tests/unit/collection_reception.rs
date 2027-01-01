//! Coverage, permutation and exact physical limits at the receiver boundary.
use super::{
    abi, ByteBudget, CollectionPlan, CollectionReception, PointCollectionResult,
    PointCollectionStatus, SdkBudget, NG_STATUS_INVALID_BUFFER,
};
use ng_gateway_models::key::{PointKey, SnapshotScope};
use ng_gateway_sdk::{collection::plan::CollectionPointSpec, southward::types::DataPointType};
use std::{error::Error, num::NonZeroU32, sync::Arc};

#[test]
fn permutation_is_paid_once_and_cannot_hide_a_duplicate() -> Result<(), Box<dyn Error>> {
    for n in [4usize, 65, 100_000] {
        let plan = CollectionPlan::new(
            (0..n).map(|i| CollectionPointSpec {
                device_id: 7,
                point_id: (1 + i * 2) as i32,
                key: PointKey::new(i as u32, NonZeroU32::MIN),
                scope: SnapshotScope::Telemetry,
                point_key: "meter",
                kind: DataPointType::Telemetry,
            }),
            SdkBudget::try_new(32 * 1024 * 1024)?,
        )?;
        let coverage = plan
            .points()
            .iter()
            .enumerate()
            .map(|(i, p)| PointCollectionResult {
                point_id: p.point_id,
                status: if i == 1 {
                    PointCollectionStatus::Missing
                } else {
                    PointCollectionStatus::Observed
                },
            })
            .collect::<Vec<_>>();
        let bytes = n.div_ceil(64) * 8;
        let pending = ByteBudget::try_new(ByteBudget::control_bytes()? + bytes)?;
        let baseline = pending.used_bytes();
        let hold = pending.reserve(1).ok_or("hold")?;
        for reverse in [false, true] {
            let mut decoder = CollectionReception::new(&plan, &coverage);
            if reverse {
                assert_eq!(
                    decoder.resolve(&pending, 7, true, 0, 5),
                    Err(abi::NG_STATUS_SAMPLE_CAPACITY)
                );
            } else {
                for index in plan.projected(&coverage) {
                    decoder
                        .resolve(&pending, 7, true, 0, coverage[index].point_id)
                        .map_err(|_| "ordered sample")?;
                }
                assert_eq!(pending.used_bytes(), baseline + 1);
                decoder.finish().map_err(|_| "complete")?;
            }
        }
        drop(hold);
        let mut decoder = CollectionReception::new(&plan, &coverage);
        for i in (0..n).rev().filter(|&i| i != 1) {
            let (ordinal, key, status) = decoder
                .resolve(&pending, 7, true, 0, coverage[i].point_id)
                .map_err(|_| "reverse")?;
            assert_eq!(ordinal, i);
            assert!(Arc::ptr_eq(&plan.points()[i].point_key, key));
            assert_eq!(status, PointCollectionStatus::Observed);
        }
        assert_eq!(pending.used_bytes(), baseline + bytes);
        decoder.finish().map_err(|_| "reverse completion")?;
        assert_eq!(pending.used_bytes(), baseline);
        for (device, telemetry, group, id) in [
            (7, true, 0, 1),
            (7, true, 0, 2),
            (7, true, 0, 3),
            (7, false, 0, 5),
            (8, true, 0, 5),
            (7, true, 2, 5),
        ] {
            let mut decoder = CollectionReception::new(&plan, &coverage);
            decoder
                .resolve(&pending, 7, true, 0, 1)
                .map_err(|_| "prefix")?;
            assert_eq!(
                decoder.resolve(&pending, device, telemetry, group, id),
                Err(NG_STATUS_INVALID_BUFFER)
            );
        }
        let mut decoder = CollectionReception::new(&plan, &coverage);
        decoder
            .resolve(&pending, 7, true, 0, 5)
            .map_err(|_| "permuted first")?;
        assert_eq!(
            decoder.resolve(&pending, 7, true, 0, 5),
            Err(NG_STATUS_INVALID_BUFFER)
        );
        drop(decoder);
        let decoder = CollectionReception::new(&plan, &coverage);
        assert_eq!(decoder.finish(), Err(NG_STATUS_INVALID_BUFFER));
        assert_eq!(pending.used_bytes(), baseline);
    }
    Ok(())
}
