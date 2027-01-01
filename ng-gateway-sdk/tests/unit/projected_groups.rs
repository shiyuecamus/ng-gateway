//! Projection order is independent of point ID density and envelope boundaries.
use super::CollectionOutput;
use crate::{
    admission::ByteBudget,
    collection::{
        plan::{CollectionPlan, CollectionPointSpec},
        CollectionContext, CollectionIdentity, PointCollectionStatus,
    },
    ingress::IngressGeneration,
    northward::NorthwardData,
    southward::types::DataPointType,
};
use chrono::Utc;
use ng_gateway_models::{
    generation::{ConfigEpoch, SessionEpoch},
    key::{PointKey, SnapshotScope},
    sample::PointSample,
    value::NGValue,
};
use std::{
    error::Error,
    num::NonZeroU32,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio_util::sync::CancellationToken;

#[test]
fn sparse_device_order_and_global_order_avoid_static_lookup() -> Result<(), Box<dyn Error>> {
    let budget = ByteBudget::try_new(160 * 1024 * 1024)?;
    let baseline = budget.used_bytes();
    for (count, stride, interleaved) in [
        (1000, 1, false),
        (1000, 1, true),
        (10000, 2, false),
        (10000, 2, true),
        (100000, 2, true),
    ] {
        let device = |i: i32| {
            if interleaved {
                i % 2 + 1
            } else {
                i / (count / 2) + 1
            }
        };
        let ids = |i| 1 + i * stride;
        let plan = CollectionPlan::new(
            (0..count).map(|i| CollectionPointSpec {
                device_id: device(i),
                point_id: ids(i),
                key: PointKey::new(i as u32, NonZeroU32::MIN),
                scope: SnapshotScope::Telemetry,
                kind: DataPointType::Telemetry,
                point_key: "value",
            }),
            budget.clone(),
        )?;
        let context = CollectionContext::new(
            CollectionIdentity {
                generation: IngressGeneration {
                    config_epoch: ConfigEpoch::initial(),
                    session_epoch: SessionEpoch::initial(),
                },
                attempt: 1,
            },
            Arc::clone(&plan),
            Instant::now() + Duration::from_secs(30),
            CancellationToken::new(),
        )?;
        let retained = budget.used_bytes();
        for group in [false, true] {
            let mut output = CollectionOutput::new(&context, [(1, "A"), (2, "B")].into_iter(), 0)?;
            for position in 0..count {
                let i = if group && interleaved {
                    2 * (position % (count / 2)) + position / (count / 2)
                } else {
                    position
                };
                let id = ids(i);
                output.project(id, 0, |point| {
                    assert_eq!(point.device_id, device(i));
                    Ok(Some(PointSample::observed(
                        id,
                        Arc::clone(&point.point_key),
                        NGValue::Int32(i),
                        Utc::now(),
                    )))
                })?;
            }
            let result = output.finish(Utc::now())?;
            assert_eq!(result.coverage().len(), count as usize);
            assert_eq!(result.data().len(), 2);
            for (position, index) in plan.projected(result.coverage()).enumerate() {
                let position = i32::try_from(position)?;
                let i = if interleaved {
                    2 * (position % (count / 2)) + position / (count / 2)
                } else {
                    position
                };
                assert_eq!(plan.points()[index].point_id, ids(i));
            }
            drop(result);
            assert_eq!(budget.used_bytes(), retained);
        }
        let mut reverse = CollectionOutput::new(&context, [(1, "A"), (2, "B")].into_iter(), 0)?;
        reverse.project(ids(count - 1), 0, |p| {
            Ok(Some(PointSample::observed(
                p.point_id,
                Arc::clone(&p.point_key),
                NGValue::Int32(1),
                Utc::now(),
            )))
        })?;
        assert!(reverse.project(ids(count - 1), 0, |_| Ok(None)).is_err());
        assert!(reverse.project(i32::MAX, 0, |_| Ok(None)).is_err());
        drop((reverse, context, plan));
        assert_eq!(budget.used_bytes(), baseline);
    }
    Ok(())
}

#[test]
fn sparse_protocol_order_skips_search_and_keeps_true_missing() -> Result<(), Box<dyn Error>> {
    let budget = ByteBudget::try_new(160 * 1024 * 1024)?;
    let baseline = budget.used_bytes();
    for (count, irregular) in [(4, false), (1000, true), (10000, false), (100000, false)] {
        let id_of = |i: i32| 1 + 2 * i + if irregular { i / 3 } else { 0 };
        let plan = CollectionPlan::new(
            (0..count).map(|i| CollectionPointSpec {
                device_id: 1,
                point_id: id_of(i),
                key: PointKey::new(i as u32, NonZeroU32::MIN),
                scope: SnapshotScope::Telemetry,
                kind: DataPointType::Telemetry,
                point_key: "signal",
            }),
            budget.clone(),
        )?;
        let context = CollectionContext::new(
            CollectionIdentity {
                generation: IngressGeneration {
                    config_epoch: ConfigEpoch::initial(),
                    session_epoch: SessionEpoch::initial(),
                },
                attempt: 1,
            },
            Arc::clone(&plan),
            Instant::now() + Duration::from_secs(30),
            CancellationToken::new(),
        )?;
        let retained = budget.used_bytes();
        for missing in [false, true] {
            let mut output = CollectionOutput::new(&context, [(1, "device")].into_iter(), 0)?;
            for (ordinal, id) in [
                (0, id_of(1)),
                (count as usize, id_of(0)),
                (usize::MAX, i32::MAX),
            ] {
                assert!(output
                    .project_at(ordinal, id, 0, |_| panic!(
                        "foreign ordinal reached factory"
                    ))
                    .is_err());
            }
            let indices = (0..count).rev().filter(|&i| !missing || i % 17 != 2);
            for i in indices.clone() {
                let id = id_of(i);
                output.project_at(i as usize, id, 0, |p| {
                    Ok(Some(PointSample::observed(
                        id,
                        Arc::clone(&p.point_key),
                        NGValue::Int32(i),
                        Utc::now(),
                    )))
                })?;
            }
            assert!(output
                .project_at(0, id_of(0), 0, |_| panic!("duplicate reached factory"))
                .is_err());
            let outcome = output.finish(Utc::now())?;
            let [NorthwardData::Telemetry(data)] = outcome.data() else {
                return Err("expected telemetry".into());
            };
            assert!(data
                .values
                .iter()
                .map(|s| s.point_id)
                .eq(indices.map(id_of)));
            assert_eq!(outcome.coverage().len(), count as usize);
            for (i, p) in outcome.coverage().iter().enumerate() {
                assert_eq!(
                    p.status == PointCollectionStatus::Missing,
                    missing && i % 17 == 2
                );
                assert_eq!(plan.point_index(p.point_id), Some(i));
                assert_eq!(plan.point_index(p.point_id + 1), None);
            }
            drop(outcome);
            assert_eq!(budget.used_bytes(), retained);
        }
        drop((context, plan));
        assert_eq!(budget.used_bytes(), baseline);
    }
    Ok(())
}

#[test]
fn sealed_ordinals_succeed_even_when_the_id_fallback_cannot_resolve() -> Result<(), Box<dyn Error>>
{
    let budget = ByteBudget::try_new(1024 * 1024)?;
    let baseline = budget.used_bytes();
    let mut plan = CollectionPlan::new(
        (0..6).map(|i| CollectionPointSpec {
            device_id: 1 + i % 2,
            point_id: 10 + i,
            key: PointKey::new(i as u32, NonZeroU32::MIN),
            scope: SnapshotScope::Telemetry,
            kind: DataPointType::Telemetry,
            point_key: "value",
        }),
        budget.clone(),
    )?;
    // Mutate only this private fixture after its two envelope orders are sealed.
    // All subsequent IDs now fall below the search range. Any accidental fallback
    // on a bound item fails before its value factory can run.
    Arc::get_mut(&mut plan).ok_or("shared fixture")?.points[0].point_id = 100;
    let context = CollectionContext::new(
        CollectionIdentity {
            generation: IngressGeneration {
                config_epoch: ConfigEpoch::initial(),
                session_epoch: SessionEpoch::initial(),
            },
            attempt: 1,
        },
        Arc::clone(&plan),
        Instant::now() + Duration::from_secs(30),
        CancellationToken::new(),
    )?;
    assert!(plan.points()[1..]
        .iter()
        .all(|p| plan.point_index(p.point_id).is_none()));
    let output = || CollectionOutput::new(&context, [(1, "A"), (2, "B")].into_iter(), 0);
    assert!(output()?
        .project(15, 0, |_| panic!("unbound point accepted"))
        .is_err());
    for (explicit, order) in [
        (false, [0, 1, 2, 3, 4, 5]),
        (false, [0, 2, 4, 1, 3, 5]),
        (true, [5, 4, 3, 2, 1, 0]),
    ] {
        let mut current = output()?;
        for ordinal in order {
            let id = plan.points()[ordinal].point_id;
            if explicit {
                current.project_at(ordinal, id, 0, |_| Ok(None))?;
            } else {
                current.project(id, 0, |_| Ok(None))?;
            }
        }
        assert_eq!(current.finish(Utc::now())?.coverage().len(), 6);
    }
    drop((context, plan));
    assert_eq!(budget.used_bytes(), baseline);
    Ok(())
}
