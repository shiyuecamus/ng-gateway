//! Test the private staging owner without loading a driver or requiring a wire peer.

use super::super::{sample, Fixture};
use crate::southward::{ingress::preparation::NativePreparation, state::StagedSlotUpdate};
use chrono::Utc;
use ng_gateway_domain::settings::Southward;
use ng_gateway_models::{
    sample::PointSample,
    value::{data_type::DataType, NGValue},
};
use ng_gateway_sdk::ingress::{IngressError, SampleIngress};
use std::{alloc::Layout, error::Error, sync::Arc};

#[test]
fn native_projection_holds_only_private_updates_until_full_disposition(
) -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new(DataType::UInt16, Southward::default())?;
    fixture.accept(vec![
        sample(7, NGValue::UInt16(1)),
        sample(8, NGValue::UInt16(2)),
    ])?;
    let generation = fixture.ingress.generation()?;
    let runtime = fixture.ingress.runtime()?;
    let store = fixture.ingress.require_state_store()?;
    let binding = fixture
        .ingress
        .bind_collection(fixture.coverage(runtime.pending_ingress.sdk().clone())?)?;
    let version = store.load();
    let prepare = || {
        NativePreparation::new(
            &fixture.ingress,
            &runtime,
            &store,
            &version,
            &binding,
            generation,
        )
    };
    let points = binding.plan().points();
    let value = |index: usize, value| {
        PointSample::observed(
            points[index].point_id,
            Arc::clone(&points[index].point_key),
            value,
            Utc::now(),
        )
    };
    let budget = runtime.pending_ingress.host();
    let baseline = budget.used_bytes();
    let bytes = Layout::array::<StagedSlotUpdate>(points.len())?.size();
    let hold = budget
        .reserve(budget.limit() - baseline - bytes + 1)
        .ok_or("reserve competing work")?;
    assert!(matches!(
        prepare(),
        Err(IngressError::BudgetExceeded {
            scope: "pending ingress bytes",
            ..
        })
    ));
    assert_eq!(budget.used_bytes(), budget.limit() - bytes + 1);
    drop(hold);

    let mut mismatched = value(1, NGValue::UInt16(4));
    mismatched.point_key = Arc::from(points[1].point_key.as_ref());
    for (ordinal, last) in [
        (1, value(1, NGValue::Boolean(true))),
        (0, value(1, NGValue::UInt16(4))),
        (1, mismatched),
    ] {
        let mut staged = prepare()?;
        staged.stage(0, &value(0, NGValue::UInt16(3)))?;
        assert_eq!(staged.batches.updates.len(), 1);
        assert_eq!(budget.used_bytes(), baseline + bytes);
        let result = staged.stage(ordinal, &last);
        if matches!(last.value, Some(NGValue::Boolean(_))) {
            assert!(matches!(
                result,
                Err(IngressError::TypeMismatch { point_id: 8 })
            ));
        } else {
            assert!(matches!(
                result,
                Err(IngressError::InvalidSample { point_id: 8, .. })
            ));
        }
        drop(staged);
        assert_eq!(budget.used_bytes(), baseline);
        assert!(Arc::ptr_eq(&version, &store.load()));
    }
    let mut valid = prepare()?;
    for ordinal in [1, 0] {
        valid.stage(
            ordinal,
            &value(ordinal, NGValue::UInt16(10 + ordinal as u16)),
        )?;
    }
    assert_eq!(valid.batches.updates.len(), 2);
    assert!(Arc::ptr_eq(&version, &store.load()));
    drop(valid);
    assert_eq!(budget.used_bytes(), baseline);
    Ok(())
}
