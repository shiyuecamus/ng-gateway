//! Actual native TCP polling through the admitted host result owner.

use super::*;
use crate::handle::control_tests::native_peer::ControlPeer;
use ::anyhow::Result as AnyhowResult;
use ng_gateway_models::{
    collection::{CollectionPlanCacheKey, SessionCapabilities},
    generation::{ActivationGeneration, ConfigEpoch, SessionEpoch, SessionGeneration},
    sample::{Freshness, QualityValidity},
};
use ng_gateway_sdk::{
    admission::ByteBudget,
    collection::{
        plan::CollectionPlan, CollectionContext, CollectionIdentity, PointCollectionStatus,
    },
};

/// Exercise native physical coalescing, exact coverage, mixed envelope kinds,
/// pre-I/O denial, cancellation and subsequent recovery on the same connection.
#[tokio::test]
async fn polling_alias_result_retains_credit_through_host_disposition_and_recovers(
) -> AnyhowResult<()> {
    let peer = ControlPeer::connect().await?;
    let handle = handle();
    handle.attach_session(peer.session.clone());
    let first = point("nsu=urn:physical-A;s=output")?;
    let mut attribute = first.clone();
    attribute.id = 4;
    attribute.key = "attribute-alias".into();
    attribute.r#type = DataPointType::Attribute;
    let mut mismatch = first.clone();
    mismatch.id = 5;
    mismatch.key = "wrong-wire".into();
    mismatch.data_type = DataType::Float64;
    let points: Vec<Arc<dyn RuntimePoint>> =
        vec![Arc::new(first), Arc::new(attribute), Arc::new(mismatch)];
    let items: Vec<CollectItem> = vec![(Arc::new(device()), points.into())];
    let budget = {
        let root = ByteBudget::control_bytes().expect("test root layout");
        ByteBudget::try_new(root.checked_add(65536).expect("test quota total"))
            .expect("test budget admission")
    };
    let expected = CollectionPlan::from_items(&items, budget.clone())?;
    let metadata = expected.retained_bytes();
    let context = |plan: &Arc<CollectionPlan>, attempt| {
        CollectionContext::new(
            CollectionIdentity {
                generation: IngressGeneration {
                    config_epoch: ConfigEpoch::initial(),
                    session_epoch: SessionEpoch::from_raw(2).expect("nonzero test epoch"),
                },
                attempt,
            },
            Arc::clone(plan),
            Instant::now() + Duration::from_secs(5),
            CancellationToken::new(),
        )
    };
    let plan_budget = {
        let root = ByteBudget::control_bytes().expect("test root layout");
        ByteBudget::try_new(root.checked_add(65536).expect("test quota total"))
            .expect("test budget admission")
    };
    let capabilities = handle
        .session_capabilities()
        .unwrap_or_else(SessionCapabilities::static_default);
    let plan_key = CollectionPlanCacheKey {
        activation_generation: ActivationGeneration::initial(),
        session_generation: SessionGeneration::initial(),
        capabilities,
        concurrency_profile: 1,
    };
    let compiled = handle.compile_collection_plan(&items, &expected, plan_key, &plan_budget)?;
    let before = peer.reads.load(Ordering::Acquire);
    let result = handle
        .execute_compiled_plan(&compiled, context(&expected, 1)?)
        .await?;
    assert_eq!(peer.reads.load(Ordering::Acquire), before + 1);
    assert_eq!(
        result
            .coverage()
            .iter()
            .map(|entry| (entry.point_id, entry.status))
            .collect::<Vec<_>>(),
        [
            (3, PointCollectionStatus::Observed),
            (4, PointCollectionStatus::Observed),
            (5, PointCollectionStatus::Unavailable)
        ]
    );
    assert_eq!(
        budget.used_bytes(),
        metadata + result.retained_bytes() + ByteBudget::control_bytes().expect("root layout")
    );
    assert!(budget.used_bytes() > ByteBudget::control_bytes().expect("root layout"));
    assert_eq!(result.data().len(), 2);
    for envelope in result.data() {
        let values = match envelope {
            NorthwardData::Telemetry(data) => &data.values,
            NorthwardData::Attributes(data) => &data.client_attributes,
            _ => anyhow::bail!("unexpected collection envelope"),
        };
        for sample in values {
            let configured = expected
                .points()
                .iter()
                .find(|point| point.point_id == sample.point_id)
                .ok_or_else(|| anyhow::anyhow!("unexpected collection point"))?;
            assert!(Arc::ptr_eq(&configured.point_key, &sample.point_key));
            if sample.point_id == 5 {
                assert_eq!(sample.value, None);
                assert_eq!(sample.freshness, Freshness::Stale);
                assert_eq!(sample.source_quality.validity, QualityValidity::Unknown);
            } else {
                assert_eq!(sample.value, Some(NGValue::Int32(0)));
                assert_eq!(sample.source_quality.validity, QualityValidity::Good);
            }
        }
    }
    let expected_coverage = result.coverage().to_vec();
    drop(result);
    assert_eq!(
        budget.used_bytes(),
        metadata + ByteBudget::control_bytes().expect("root layout")
    );
    // Queue metadata must be admitted before output saturation. A later
    // context is denied independently, while this original context can still
    // exercise output refusal without sending another native Read.
    let admitted = context(&expected, 2)?;
    let denied = budget
        .reserve(budget.limit() - budget.used_bytes())
        .ok_or_else(|| anyhow::anyhow!("remaining collection capacity"))?;
    assert!(matches!(
        context(&expected, 3),
        Err(DriverError::ResourceExhausted { .. })
    ));
    assert!(matches!(
        handle
            .execute_compiled_plan(&compiled, admitted.clone())
            .await,
        Err(DriverError::ResourceExhausted { .. })
    ));
    assert_eq!(budget.used_bytes(), budget.limit());
    drop(denied);
    drop(admitted);
    assert_eq!(
        budget.used_bytes(),
        metadata + ByteBudget::control_bytes().expect("root layout")
    );
    assert_eq!(peer.reads.load(Ordering::Acquire), before + 1);
    let cancelled = context(&expected, 4)?;
    cancelled.cancellation().cancel();
    assert!(matches!(
        handle.execute_compiled_plan(&compiled, cancelled).await,
        Err(DriverError::ServiceUnavailable)
    ));
    assert_eq!(
        budget.used_bytes(),
        metadata + ByteBudget::control_bytes().expect("root layout")
    );
    assert_eq!(peer.reads.load(Ordering::Acquire), before + 1);
    let recovered = handle
        .execute_compiled_plan(&compiled, context(&expected, 5)?)
        .await?;
    assert_eq!(peer.reads.load(Ordering::Acquire), before + 2);
    assert_eq!(recovered.coverage(), expected_coverage.as_slice());
    drop(recovered);
    assert_eq!(
        budget.used_bytes(),
        metadata + ByteBudget::control_bytes().expect("root layout")
    );
    drop(compiled);
    assert_eq!(
        plan_budget.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    drop(expected);
    assert_eq!(
        budget.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    assert!(handle.detach_session(&peer.session));
    peer.stop().await
}
