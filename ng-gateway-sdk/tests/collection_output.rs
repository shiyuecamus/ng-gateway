use bytes::{Bytes, BytesMut};
use chrono::Utc;
use ng_gateway_models::{
    collection::{CollectionPlanCacheKey, SessionCapabilities},
    generation::{ActivationGeneration, ConfigEpoch, SessionEpoch, SessionGeneration},
    key::{PointKey, SnapshotScope},
    sample::PointSample,
    value::{binary::BinaryValue, NGValue},
};
use ng_gateway_sdk::{
    admission::ByteBudget,
    collection::{
        compiled::EmptyProtocolPlan,
        output::CollectionOutput,
        plan::{CollectionPlan, CollectionPointSpec},
        CollectionContext, CollectionIdentity, CollectionPoint, PointCollectionStatus,
    },
    error::DriverError,
    ingress::IngressGeneration,
    northward::NorthwardData,
    southward::types::DataPointType,
};

use std::{
    alloc::Layout,
    error::Error,
    iter, mem,
    num::NonZeroU32,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;

/// Observe actual byte-owner destruction without a global allocator hook.
struct ObservedBacking {
    /// Material allocated by the admitted projection factory.
    bytes: Box<[u8]>,
    /// Shared charge that must remain held through destruction.
    budget: ByteBudget,
    /// Captured charge before the backing itself is released.
    observed: Arc<AtomicUsize>,
}

impl AsRef<[u8]> for ObservedBacking {
    fn as_ref(&self) -> &[u8] {
        &self.bytes
    }
}

impl Drop for ObservedBacking {
    fn drop(&mut self) {
        self.observed
            .store(self.budget.used_bytes(), Ordering::SeqCst);
    }
}

fn context(budget: ByteBudget) -> Result<CollectionContext, DriverError> {
    CollectionContext::new(
        CollectionIdentity {
            generation: IngressGeneration {
                config_epoch: ConfigEpoch::initial(),
                session_epoch: SessionEpoch::from_raw(2).expect("nonzero test epoch"),
            },
            attempt: 3,
        },
        CollectionPlan::new(
            ([CollectionPoint {
                device_id: 10,
                point_id: 7,
                key: PointKey::new(0, NonZeroU32::MIN),
                scope: SnapshotScope::Telemetry,
                point_key: Arc::from("value"),
                kind: DataPointType::Telemetry,
            }])
            .iter()
            .map(CollectionPointSpec::from),
            budget,
        )?,
        Instant::now() + Duration::from_secs(5),
        CancellationToken::new(),
    )
}

#[test]
fn exhausted_capacity_rejects_output_before_a_projection_factory_exists(
) -> Result<(), Box<dyn Error>> {
    let root51 = ByteBudget::control_bytes().expect("test root layout");
    let budget = ByteBudget::try_new(root51.checked_add(8192).expect("test quota total"))
        .expect("test budget admission");
    let context = context(budget.clone())?;
    let occupied = budget
        .reserve(budget.limit() - budget.used_bytes())
        .ok_or("remaining capacity denied")?;
    assert!(matches!(
        CollectionOutput::new(&context, iter::once((10, "device")), 0),
        Err(DriverError::ResourceExhausted { .. })
    ));
    assert_eq!(budget.used_bytes(), budget.limit());
    drop(occupied);
    drop(context);
    assert_eq!(budget.used_bytes(), root51);
    Ok(())
}

#[test]
fn full_shared_budget_prevents_variable_projection_but_allows_the_admitted_scalar_and_transfer(
) -> Result<(), Box<dyn Error>> {
    let root52 = ByteBudget::control_bytes().expect("test root layout");
    let budget = ByteBudget::try_new(root52.checked_add(8192).expect("test quota total"))
        .expect("test budget admission");
    let context = context(budget.clone())?;
    let mut output = CollectionOutput::new(&context, iter::once((10, "device")), 0)?;
    let fixed = budget.used_bytes();
    let occupied = budget
        .reserve(budget.limit() - fixed)
        .ok_or("remaining budget denied")?;
    let called = AtomicBool::new(false);
    assert!(matches!(
        output.project(7, 64, |_| {
            called.store(true, Ordering::SeqCst);
            Ok(None)
        }),
        Err(DriverError::ResourceExhausted { .. })
    ));
    assert!(!called.load(Ordering::SeqCst));
    output.project(7, 0, |point| {
        Ok(Some(PointSample::observed(
            point.point_id,
            Arc::clone(&point.point_key),
            NGValue::Int32(42),
            Utc::now(),
        )))
    })?;
    let outcome = output.finish(Utc::now())?;
    assert_eq!(
        outcome.coverage()[0].status,
        PointCollectionStatus::Observed
    );
    let [NorthwardData::Telemetry(data)] = outcome.data() else {
        return Err("missing admitted scalar output".into());
    };
    assert_eq!(data.values[0].value, Some(NGValue::Int32(42)));
    assert!(budget.used_bytes() <= budget.limit());
    drop(outcome);
    drop(context);
    assert_eq!(
        budget.used_bytes(),
        occupied.bytes() + ByteBudget::control_bytes().expect("root layout")
    );
    drop(occupied);
    assert_eq!(
        budget.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    Ok(())
}

#[test]
fn original_cancellation_and_identity_denial_never_invoke_the_factory() -> Result<(), Box<dyn Error>>
{
    let root53 = ByteBudget::control_bytes().expect("test root layout");
    let budget = ByteBudget::try_new(root53.checked_add(8192).expect("test quota total"))
        .expect("test budget admission");
    let context = context(budget.clone())?;
    let mut output = CollectionOutput::new(&context, iter::once((10, "device")), 0)?;
    let called = AtomicBool::new(false);
    assert!(matches!(
        output.project(8, 0, |_| {
            called.store(true, Ordering::SeqCst);
            Ok(None)
        }),
        Err(DriverError::ValidationError(_))
    ));
    context.cancellation().cancel();
    assert!(matches!(
        output.project(7, 0, |_| {
            called.store(true, Ordering::SeqCst);
            Ok(None)
        }),
        Err(DriverError::ServiceUnavailable)
    ));
    assert!(!called.load(Ordering::SeqCst));
    drop(output);
    drop(context);
    assert_eq!(
        budget.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    Ok(())
}

#[test]
fn retained_native_ownership_and_unused_credit_end_with_the_actual_result(
) -> Result<(), Box<dyn Error>> {
    let root54 = ByteBudget::control_bytes().expect("test root layout");
    let budget = ByteBudget::try_new(root54.checked_add(8192).expect("test quota total"))
        .expect("test budget admission");
    let context = context(budget.clone())?;
    let semaphore = Arc::new(Semaphore::new(1));
    let mut output = CollectionOutput::new(&context, iter::once((10, "device")), 1)?
        .with_permit(Arc::clone(&semaphore).try_acquire_owned()?)?;
    let fixed = budget.used_bytes();
    output.project(7, 256, |_| Ok(None))?;
    assert_eq!(budget.used_bytes(), fixed);
    let result = output.finish(Utc::now())?;
    assert_eq!(result.coverage()[0].status, PointCollectionStatus::Missing);
    assert!(result.data().is_empty());
    assert_eq!(semaphore.available_permits(), 0);
    drop(result);
    assert_eq!(semaphore.available_permits(), 1);
    drop(context);
    assert_eq!(
        budget.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    Ok(())
}

#[test]
fn rejected_factory_payload_dies_before_its_working_credit_is_returned(
) -> Result<(), Box<dyn Error>> {
    let root55 = ByteBudget::control_bytes().expect("test root layout");
    let budget = ByteBudget::try_new(root55.checked_add(8192).expect("test quota total"))
        .expect("test budget admission");
    let context = context(budget.clone())?;
    let observed = Arc::new(AtomicUsize::new(0));
    let mut output = CollectionOutput::new(&context, iter::once((10, "device")), 0)?;
    let fixed = budget.used_bytes();
    let result = output.project(7, 512, |point| {
        let value = Bytes::from_owner(ObservedBacking {
            bytes: vec![9; 64].into_boxed_slice(),
            budget: budget.clone(),
            observed: Arc::clone(&observed),
        });
        Ok(Some(PointSample::observed(
            8,
            Arc::clone(&point.point_key),
            NGValue::Binary(value.as_ref().into()),
            Utc::now(),
        )))
    });
    assert!(matches!(result, Err(DriverError::ValidationError(_))));
    assert_eq!(observed.load(Ordering::SeqCst), fixed + 512);
    assert_eq!(budget.used_bytes(), fixed);
    drop(output);
    drop(context);
    assert_eq!(
        budget.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    Ok(())
}

#[test]
fn cancellation_during_metadata_planning_cannot_authorize_sample_storage(
) -> Result<(), Box<dyn Error>> {
    let root56 = ByteBudget::control_bytes().expect("test root layout");
    let budget = ByteBudget::try_new(root56.checked_add(8192).expect("test quota total"))
        .expect("test budget admission");
    let context = context(budget.clone())?;
    let cancel = context.cancellation().clone();
    let devices = iter::once((10, "device")).inspect(move |_| {
        cancel.cancel();
    });
    let result = CollectionOutput::new(&context, devices, 0);
    assert!(matches!(result, Err(DriverError::ServiceUnavailable)));
    drop(context);
    assert_eq!(
        budget.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    Ok(())
}

#[test]
fn variable_string_projection_uses_its_admitted_arc_layout() -> Result<(), Box<dyn Error>> {
    let root57 = ByteBudget::control_bytes().expect("test root layout");
    let budget = ByteBudget::try_new(root57.checked_add(8192).expect("test quota total"))
        .expect("test budget admission");
    let context = context(budget.clone())?;
    let mut output = CollectionOutput::new(&context, iter::once((10, "device")), 0)?;
    let value = "设备";
    let maximum = Layout::new::<[usize; 2]>()
        .extend(Layout::array::<u8>(value.len())?)?
        .0
        .pad_to_align()
        .size();
    let fixed = budget.used_bytes();
    let occupied = budget
        .reserve(budget.limit() - fixed - maximum)
        .ok_or("remaining budget denied")?;
    output.project(7, maximum, |point| {
        Ok(Some(PointSample::observed(
            point.point_id,
            Arc::clone(&point.point_key),
            NGValue::String(Arc::from(value)),
            Utc::now(),
        )))
    })?;
    assert_eq!(budget.used_bytes(), budget.limit());
    let outcome = output.finish(Utc::now())?;
    let [NorthwardData::Telemetry(data)] = outcome.data() else {
        return Err("missing variable string result".into());
    };
    assert_eq!(
        data.values[0].value,
        Some(NGValue::String(Arc::from(value)))
    );
    drop(outcome);
    drop(context);
    assert_eq!(
        budget.used_bytes(),
        occupied.bytes() + ByteBudget::control_bytes().expect("root layout")
    );
    drop(occupied);
    assert_eq!(
        budget.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    Ok(())
}

#[test]
fn device_kind_routing_preserves_canonical_coverage_from_unsorted_configuration(
) -> Result<(), Box<dyn Error>> {
    let root58 = ByteBudget::control_bytes().expect("test root layout");
    let budget = ByteBudget::try_new(root58.checked_add(16384).expect("test quota total"))
        .expect("test budget admission");
    let base = context(budget.clone())?;
    let context = CollectionContext::new(
        base.identity(),
        CollectionPlan::new(
            ([
                CollectionPoint {
                    device_id: 20,
                    point_id: 9,
                    key: PointKey::new(2, NonZeroU32::MIN),
                    scope: SnapshotScope::ClientAttribute,
                    point_key: Arc::from("other"),
                    kind: DataPointType::Attribute,
                },
                CollectionPoint {
                    device_id: 10,
                    point_id: 7,
                    key: PointKey::new(0, NonZeroU32::MIN),
                    scope: SnapshotScope::Telemetry,
                    point_key: Arc::from("telemetry"),
                    kind: DataPointType::Telemetry,
                },
                CollectionPoint {
                    device_id: 10,
                    point_id: 8,
                    key: PointKey::new(1, NonZeroU32::MIN),
                    scope: SnapshotScope::ClientAttribute,
                    point_key: Arc::from("attribute"),
                    kind: DataPointType::Attribute,
                },
                CollectionPoint {
                    device_id: 10,
                    point_id: 10,
                    key: PointKey::new(3, NonZeroU32::MIN),
                    scope: SnapshotScope::SharedAttribute,
                    point_key: Arc::from("shared"),
                    kind: DataPointType::Attribute,
                },
                CollectionPoint {
                    device_id: 10,
                    point_id: 11,
                    key: PointKey::new(4, NonZeroU32::MIN),
                    scope: SnapshotScope::ServerAttribute,
                    point_key: Arc::from("server"),
                    kind: DataPointType::Attribute,
                },
            ])
            .iter()
            .map(CollectionPointSpec::from),
            budget.clone(),
        )?,
        base.deadline(),
        CancellationToken::new(),
    )?;
    drop(base);
    let mut output =
        CollectionOutput::new(&context, [(20, "second"), (10, "first")].into_iter(), 0)?;
    for point_id in [8, 11, 9, 7, 10] {
        output.project(point_id, 0, |point| {
            Ok(Some(PointSample::observed(
                point.point_id,
                Arc::clone(&point.point_key),
                NGValue::Int32(point_id),
                Utc::now(),
            )))
        })?;
    }
    let outcome = output.finish(Utc::now())?;
    assert_eq!(
        outcome
            .coverage()
            .iter()
            .map(|point| point.point_id)
            .collect::<Vec<_>>(),
        [7, 8, 9, 10, 11]
    );
    assert!(outcome.fully_observed());
    let [NorthwardData::Telemetry(first), NorthwardData::Attributes(second), NorthwardData::Attributes(other)] =
        outcome.data()
    else {
        return Err("wrong device/namespace envelope routing".into());
    };
    assert_eq!(
        (
            first.device_id,
            first.device_name.as_str(),
            first.values[0].point_id
        ),
        (10, "first", 7)
    );
    assert_eq!(second.shared_attributes[0].point_id, 10);
    assert_eq!(second.server_attributes[0].point_id, 11);
    assert_eq!(
        (second.device_id, second.client_attributes[0].point_id),
        (10, 8)
    );
    assert_eq!(
        (
            other.device_id,
            other.device_name.as_str(),
            other.client_attributes[0].point_id
        ),
        (20, "second", 9)
    );
    drop(outcome);
    drop(context);
    assert_eq!(
        budget.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    Ok(())
}

#[test]
fn compacted_result_retains_independent_native_bytes_without_a_second_host_reservation(
) -> Result<(), Box<dyn Error>> {
    let root59 = ByteBudget::control_bytes().expect("test root layout");
    let budget = ByteBudget::try_new(root59.checked_add(8192).expect("test quota total"))
        .expect("test budget admission");
    let context = context(budget.clone())?;
    let native = Arc::new(Semaphore::new(8192));
    let mut output = CollectionOutput::new(&context, iter::once((10, "device")), 0)?;
    output.project(7, 0, |point| {
        Ok(Some(PointSample::observed(
            point.point_id,
            Arc::clone(&point.point_key),
            NGValue::Int32(42),
            Utc::now(),
        )))
    })?;
    let outcome = output.finish(Utc::now())?;
    let bytes = outcome.retained_bytes();
    let permit = Arc::clone(&native).try_acquire_many_owned(u32::try_from(bytes)?)?;
    let before = budget.used_bytes();
    let outcome = outcome.with_byte_quota(permit)?;
    assert_eq!(budget.used_bytes(), before);
    assert_eq!(native.available_permits(), 8192 - bytes);
    drop(outcome);
    assert_eq!(native.available_permits(), 8192);
    drop(context);
    assert_eq!(
        budget.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    Ok(())
}

fn aliases(budget: ByteBudget) -> Result<CollectionContext, DriverError> {
    let base = context(budget.clone())?;
    CollectionContext::new(
        base.identity(),
        CollectionPlan::new(
            ([7, 8, 9].map(|point_id| CollectionPoint {
                device_id: 10,
                point_id,
                key: PointKey::new((point_id - 7) as u32, NonZeroU32::MIN),
                scope: SnapshotScope::Telemetry,
                point_key: Arc::from(format!("value-{point_id}")),
                kind: DataPointType::Telemetry,
            }))
            .iter()
            .map(CollectionPointSpec::from),
            budget,
        )?,
        base.deadline(),
        CancellationToken::new(),
    )
}

#[test]
fn shared_text_aliases_keep_one_backing_and_one_charge_at_the_full_global_limit(
) -> Result<(), Box<dyn Error>> {
    let root60 = ByteBudget::control_bytes().expect("test root layout");
    let budget = ByteBudget::try_new(root60.checked_add(8192).expect("test quota total"))
        .expect("test budget admission");
    let context = aliases(budget.clone())?;
    let mut output = CollectionOutput::new(&context, iter::once((10, "device")), 0)?;
    let text = "共享原始文本";
    let backing = Layout::new::<[usize; 2]>()
        .extend(Layout::array::<u8>(text.len())?)?
        .0
        .pad_to_align()
        .size();
    let arena = mem::size_of::<NGValue>();
    let fixed = output.admitted_bytes();
    let occupied = budget
        .reserve(budget.limit() - budget.used_bytes() - arena - backing)
        .ok_or("remaining budget denied")?;
    let called = AtomicUsize::new(0);
    output.with_shared_value(
        backing,
        || {
            called.fetch_add(1, Ordering::SeqCst);
            Ok(NGValue::String(Arc::from(text)))
        },
        |output, wire| {
            for point_id in [7, 8, 9] {
                output.project(point_id, 0, |point| {
                    Ok(Some(PointSample::observed(
                        point.point_id,
                        Arc::clone(&point.point_key),
                        wire.clone(),
                        Utc::now(),
                    )))
                })?;
            }
            Ok(())
        },
    )?;
    assert_eq!(called.load(Ordering::SeqCst), 1);
    assert_eq!(budget.used_bytes(), budget.limit());
    assert_eq!(output.admitted_bytes() - fixed, arena + backing);
    let outcome = output.finish(Utc::now())?;
    let [NorthwardData::Telemetry(data)] = outcome.data() else {
        return Err("missing shared text result".into());
    };
    let owners = data
        .values
        .iter()
        .map(|sample| match &sample.value {
            Some(NGValue::String(value)) => Ok(value),
            _ => Err("wrong shared text value"),
        })
        .collect::<Result<Vec<_>, _>>()?;
    assert!(owners.iter().all(|value| Arc::ptr_eq(owners[0], value)));
    drop(outcome);
    drop(context);
    assert_eq!(
        budget.used_bytes(),
        occupied.bytes() + ByteBudget::control_bytes().expect("root layout")
    );
    drop(occupied);
    assert_eq!(
        budget.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    Ok(())
}

#[test]
fn denied_shared_value_never_runs_factory_and_failed_alias_group_cannot_finish(
) -> Result<(), Box<dyn Error>> {
    let root61 = ByteBudget::control_bytes().expect("test root layout");
    let budget = ByteBudget::try_new(root61.checked_add(8192).expect("test quota total"))
        .expect("test budget admission");
    let context = aliases(budget.clone())?;
    let mut output = CollectionOutput::new(&context, iter::once((10, "device")), 0)?;
    let occupied = budget
        .reserve(budget.limit() - budget.used_bytes())
        .ok_or("remaining budget denied")?;
    let called = AtomicBool::new(false);
    assert!(matches!(
        output.with_shared_value(
            128,
            || {
                called.store(true, Ordering::SeqCst);
                Ok(NGValue::String(Arc::from("value")))
            },
            |_, _| Ok(())
        ),
        Err(DriverError::ResourceExhausted { .. })
    ));
    assert!(!called.load(Ordering::SeqCst));
    drop(occupied);
    let result = output.with_shared_value(
        128,
        || Ok(NGValue::String(Arc::from("value"))),
        |output, wire| {
            output.project(7, 0, |point| {
                Ok(Some(PointSample::observed(
                    point.point_id,
                    Arc::clone(&point.point_key),
                    wire.clone(),
                    Utc::now(),
                )))
            })?;
            Err(DriverError::ServiceUnavailable)
        },
    );
    assert!(matches!(result, Err(DriverError::ServiceUnavailable)));
    assert!(matches!(
        output.finish(Utc::now()),
        Err(DriverError::ValidationError(_))
    ));
    drop(context);
    assert_eq!(
        budget.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    Ok(())
}

#[test]
fn shared_binary_compacts_once_before_aliasing_and_scalar_views_release_unused_material(
) -> Result<(), Box<dyn Error>> {
    let root62 = ByteBudget::control_bytes().expect("test root layout");
    let budget = ByteBudget::try_new(root62.checked_add(8192).expect("test quota total"))
        .expect("test budget admission");
    let context = aliases(budget.clone())?;
    let mut output = CollectionOutput::new(&context, iter::once((10, "device")), 0)?;
    let observed = Arc::new(AtomicUsize::new(0));
    let fixed = output.admitted_bytes();
    output.with_shared_value(
        512,
        || {
            let native = Bytes::from_owner(ObservedBacking {
                bytes: vec![5; 64].into_boxed_slice(),
                budget: budget.clone(),
                observed: Arc::clone(&observed),
            });
            Ok(NGValue::Binary(native.as_ref().into()))
        },
        |output, wire| {
            for point_id in [7, 8] {
                output.project(point_id, 0, |point| {
                    Ok(Some(PointSample::observed(
                        point.point_id,
                        Arc::clone(&point.point_key),
                        wire.clone(),
                        Utc::now(),
                    )))
                })?;
            }
            Ok(())
        },
    )?;
    assert!(observed.load(Ordering::SeqCst) >= fixed + 512);
    let before_scalar_view = output.admitted_bytes();
    output.with_shared_value(
        128,
        || Ok(NGValue::String(Arc::from("123"))),
        |output, _| {
            output.project(9, 0, |point| {
                Ok(Some(PointSample::observed(
                    point.point_id,
                    Arc::clone(&point.point_key),
                    NGValue::Int32(123),
                    Utc::now(),
                )))
            })
        },
    )?;
    assert_eq!(
        output.admitted_bytes() - before_scalar_view,
        mem::size_of::<NGValue>()
    );
    let outcome = output.finish(Utc::now())?;
    let [NorthwardData::Telemetry(data)] = outcome.data() else {
        return Err("missing shared binary result".into());
    };
    let (Some(NGValue::Binary(first)), Some(NGValue::Binary(second))) =
        (&data.values[0].value, &data.values[1].value)
    else {
        return Err("wrong shared binary values".into());
    };
    assert_eq!(first.as_ptr(), second.as_ptr());
    assert_eq!(first.as_ref(), [5; 64]);
    assert_eq!(data.values[2].value, Some(NGValue::Int32(123)));
    drop(outcome);
    drop(context);
    assert_eq!(
        budget.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    Ok(())
}

#[test]
fn unique_frozen_suffix_is_detached_before_working_credit_shrinks() -> Result<(), Box<dyn Error>> {
    let root63 = ByteBudget::control_bytes().expect("test root layout");
    let budget = ByteBudget::try_new(
        root63
            .checked_add(2 * 1024 * 1024)
            .expect("test quota total"),
    )
    .expect("test budget admission");
    let context = context(budget.clone())?;
    let mut output = CollectionOutput::new(&context, iter::once((10, "device")), 0)?;
    let mut original_suffix = 0usize;
    output.project(7, 65536 + 1024, |point| {
        let mut raw = BytesMut::with_capacity(65536);
        raw.extend_from_slice(&[9; 65536]);
        let prefix = raw.split_to(65532);
        drop(prefix);
        let suffix = raw.freeze();
        original_suffix = suffix.as_ptr() as usize;
        Ok(Some(PointSample::observed(
            point.point_id,
            Arc::clone(&point.point_key),
            NGValue::Binary(suffix.as_ref().into()),
            Utc::now(),
        )))
    })?;
    let outcome = output.finish(Utc::now())?;
    let [NorthwardData::Telemetry(data)] = outcome.data() else {
        return Err("missing binary suffix result".into());
    };
    let Some(NGValue::Binary(value)) = &data.values[0].value else {
        return Err("missing binary suffix sample".into());
    };
    assert_eq!(value.as_ref(), [9; 4]);
    assert_ne!(
        value.as_ptr() as usize,
        original_suffix,
        "visible capacity must not authorize retaining the original large backing"
    );
    drop(outcome);
    drop(context);
    assert_eq!(
        budget.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    Ok(())
}

#[test]
fn canonical_binary_transfers_exact_vec_and_aliases_at_full_credit() -> Result<(), Box<dyn Error>> {
    let root64 = ByteBudget::control_bytes().expect("test root layout");
    let budget = ByteBudget::try_new(root64.checked_add(16384).expect("test quota total"))
        .expect("test budget admission");
    let context = aliases(budget.clone())?;
    let mut output = CollectionOutput::new(&context, iter::once((10, "device")), 0)?;
    let backing = BinaryValue::heap_bytes_for_len(64).ok_or("binary layout overflow")?;
    let arena = mem::size_of::<NGValue>();
    let occupied = budget
        .reserve(budget.limit() - budget.used_bytes() - arena - backing)
        .ok_or("occupy remaining credit")?;
    let mut original = 0usize;
    output.with_shared_value(
        backing,
        || {
            let mut bytes = Vec::new();
            bytes
                .try_reserve_exact(64)
                .map_err(|_| DriverError::ResourceExhausted {
                    resource: "binary test factory capacity".into(),
                })?;
            bytes.resize(64, 7);
            original = bytes.as_ptr() as usize;
            Ok(NGValue::Binary(bytes.into()))
        },
        |output, value| {
            assert_eq!(budget.used_bytes(), budget.limit());
            for id in [7, 8, 9] {
                output.project(id, 0, |point| {
                    Ok(Some(PointSample::observed(
                        point.point_id,
                        Arc::clone(&point.point_key),
                        value.clone(),
                        Utc::now(),
                    )))
                })?;
            }
            Ok(())
        },
    )?;
    let outcome = output.finish(Utc::now())?;
    let [NorthwardData::Telemetry(data)] = outcome.data() else {
        return Err("missing exact binary result".into());
    };
    for sample in &data.values {
        let Some(NGValue::Binary(value)) = &sample.value else {
            return Err("missing exact binary alias".into());
        };
        assert_eq!(value.as_ptr() as usize, original);
        assert_eq!(value.as_ref(), [7; 64]);
    }
    drop(outcome);
    drop(context);
    assert_eq!(
        budget.used_bytes(),
        occupied.bytes() + ByteBudget::control_bytes().expect("root layout")
    );
    drop(occupied);
    assert_eq!(
        budget.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    Ok(())
}

#[test]
fn canonical_binary_shrinks_spare_vec_capacity_under_the_original_growth_peak(
) -> Result<(), Box<dyn Error>> {
    let root65 = ByteBudget::control_bytes().expect("test root layout");
    let budget = ByteBudget::try_new(
        root65
            .checked_add(2 * 1024 * 1024)
            .expect("test quota total"),
    )
    .expect("test budget admission");
    let context = context(budget.clone())?;
    let mut output = CollectionOutput::new(&context, iter::once((10, "device")), 0)?;
    let fixed = output.admitted_bytes();
    let final_bytes = BinaryValue::heap_bytes_for_len(4).ok_or("binary layout overflow")?;
    output.project(7, 65536 + final_bytes, |point| {
        let mut bytes = Vec::new();
        bytes
            .try_reserve_exact(65536)
            .map_err(|_| DriverError::ResourceExhausted {
                resource: "binary test factory capacity".into(),
            })?;
        bytes.extend_from_slice(&[4, 3, 2, 1]);
        assert!(
            budget.used_bytes()
                >= fixed + 65536 + final_bytes + ByteBudget::control_bytes().expect("root layout")
        );
        Ok(Some(PointSample::observed(
            point.point_id,
            Arc::clone(&point.point_key),
            NGValue::Binary(bytes.into()),
            Utc::now(),
        )))
    })?;
    assert_eq!(output.admitted_bytes() - fixed, final_bytes);
    let outcome = output.finish(Utc::now())?;
    drop(outcome);
    drop(context);
    assert_eq!(
        budget.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    Ok(())
}

#[test]
fn passive_coverage() -> Result<(), Box<dyn Error>> {
    let budget = ByteBudget::try_new(64 * 1024)?;
    let original = budget.used_bytes();
    let key = CollectionPlanCacheKey {
        activation_generation: ActivationGeneration::from_raw(55).ok_or("activation")?,
        session_generation: SessionGeneration::from_raw(2).ok_or("session")?,
        capabilities: SessionCapabilities::static_default(),
        concurrency_profile: 1,
    };
    let plan = EmptyProtocolPlan::try_new(key, &budget).ok_or("plan reserve")?;
    let result = plan.finish(context(budget.clone())?)?;
    assert!(result.data().is_empty());
    assert_eq!(result.coverage().len(), 1);
    assert_eq!(result.coverage()[0].point_id, 7);
    assert_eq!(result.coverage()[0].status, PointCollectionStatus::Missing);
    let stale = EmptyProtocolPlan::try_new(
        CollectionPlanCacheKey {
            session_generation: SessionGeneration::initial(),
            ..key
        },
        &budget,
    )
    .ok_or("old plan reserve")?;
    assert!(matches!(
        stale.finish(context(budget.clone())?),
        Err(DriverError::InvalidStateError(_))
    ));
    drop((result, plan, stale));
    assert_eq!(budget.used_bytes(), original);
    Ok(())
}

#[test]
fn sparse_envelopes_reuse_the_admitted_layout_until_last_outcome() -> Result<(), Box<dyn Error>> {
    let root = ByteBudget::control_bytes()?;
    let budget = ByteBudget::try_new(root + 64 * 1024)?;
    let base = context(budget.clone())?;
    let spec = |device_id, point_id, slot, point_key| CollectionPointSpec {
        device_id,
        point_id,
        key: PointKey::new(slot, NonZeroU32::MIN),
        scope: SnapshotScope::Telemetry,
        point_key,
        kind: DataPointType::Telemetry,
    };
    let configured = [
        spec(20, i32::MAX, 2, "last"),
        spec(10, 81, 0, "mid"),
        spec(20, 7, 1, "first"),
    ];
    let baseline = budget.used_bytes();
    let plan = CollectionPlan::new(configured.iter().copied(), budget.clone())?;
    let charge = plan.retained_bytes();
    assert_eq!(budget.used_bytes() - baseline, charge);
    let short = ByteBudget::try_new(root + charge - 1)?;
    assert!(matches!(
        CollectionPlan::new(configured.iter().copied(), short.clone()),
        Err(DriverError::ResourceExhausted { .. })
    ));
    assert_eq!(short.used_bytes(), root);
    let ctx = CollectionContext::new(
        base.identity(),
        Arc::clone(&plan),
        base.deadline(),
        CancellationToken::new(),
    )?;
    drop(base);
    let expected = Arc::downgrade(&plan);
    drop(plan);
    let mut outcomes = Vec::new();
    for tick in [1, 2] {
        let mut output = CollectionOutput::new(&ctx, [(20, "B"), (10, "A")].into_iter(), 0)?;
        output.project(7, 0, |_| Ok(None))?;
        for id in [i32::MAX, 81, 7] {
            output.project(id, 0, |p| {
                Ok(Some(PointSample::observed(
                    id,
                    Arc::clone(&p.point_key),
                    NGValue::Int32(tick),
                    Utc::now(),
                )))
            })?;
        }
        let called = AtomicBool::new(false);
        assert!(matches!(
            output.project(7, 0, |_| {
                called.store(true, Ordering::Relaxed);
                Ok(None)
            }),
            Err(DriverError::ValidationError(_))
        ));
        assert!(!called.load(Ordering::Relaxed));
        let result = output.finish(Utc::now())?;
        assert!(result.fully_observed());
        let [NorthwardData::Telemetry(a), NorthwardData::Telemetry(b)] = result.data() else {
            return Err("missing sparse envelope".into());
        };
        assert_eq!((a.device_id, a.values[0].point_id), (10, 81));
        assert_eq!(
            (b.device_id, b.values[0].point_id, b.values[1].point_id),
            (20, i32::MAX, 7)
        );
        assert_eq!(b.values[0].value, Some(NGValue::Int32(tick)));
        outcomes.push(result);
    }
    drop(ctx);
    drop(outcomes.pop());
    assert!(expected.upgrade().is_some());
    assert!(budget.used_bytes() >= root + charge);
    drop(outcomes);
    assert!(expected.upgrade().is_none());
    assert_eq!(budget.used_bytes(), root);
    Ok(())
}
