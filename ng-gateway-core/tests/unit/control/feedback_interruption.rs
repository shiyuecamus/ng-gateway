//! Test the real arm boundary, the worker's cancellation drop and the durable
//! completion owner together. No physical write or timer expiry releases a lock.

use super::Owner;
use crate::{control::tests::Fixture, southward::ingress::tests::Fixture as Source};
use chrono::Utc;
use ng_gateway_domain::{
    domain::control::{
        feedback::{Binding, Dispatch, Expected, Rule},
        target::ResolvedControlTarget,
    },
    settings::ControlSettings,
};
use ng_gateway_models::{
    control::{phase::ControlSendPhase, state::ControlOperationState},
    sample::{FeedbackBasis, Freshness},
    value::{data_type::DataType, NGValue},
};
use ng_gateway_repository::control_operation::RegistrationOutcome;
use ng_gateway_runtime::admission::ByteBudget;
use ng_gateway_test_support::sqlite::{self, control_registration};
use sea_orm::{ConnectionTrait, DatabaseBackend, Statement};
use serde_json::Value;
use std::{error::Error, sync::Arc, time::Duration};
use tokio::{task, time::timeout};

async fn interrupt(owner: &Owner) -> Result<(), Box<dyn Error>> {
    let mut tasks = owner.tasks.lock().await;
    tasks.abort_all();
    let retired = tasks.join_next().await.ok_or("observer task missing")?;
    assert!(retired.is_err_and(|cause| cause.is_cancelled()));
    Ok(())
}

#[tokio::test]
async fn interrupted_feedback_workers_release_the_same_slot_before_and_after_arm(
) -> Result<(), Box<dyn Error>> {
    feedback_cases(&["lost-before-arm", "lost-after-arm", "live-successor"]).await
}

#[tokio::test]
async fn feedback_loss_after_arm_cannot_complete_on_late_match() -> Result<(), Box<dyn Error>> {
    feedback_cases(&["gap-after-arm"]).await
}

#[tokio::test]
async fn feedback_loss_and_equal_recovery_before_arm_denies_dispatch() -> Result<(), Box<dyn Error>>
{
    feedback_cases(&["gap-before-arm"]).await
}

#[tokio::test]
async fn feedback_same_value_resample_and_unrelated_loss_keep_dispatch_eligible(
) -> Result<(), Box<dyn Error>> {
    feedback_cases(&["same-value", "other-point"]).await
}

#[tokio::test]
async fn feedback_written_uses_logical_value_when_wire_is_inverted() -> Result<(), Box<dyn Error>> {
    feedback_cases(&["logical-false"]).await
}

async fn feedback_cases(keys: &[&str]) -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::with_settings(ControlSettings::default()).await?;
    let memory = ByteBudget::try_new(ByteBudget::control_bytes()? + 1024 * 1024)?;
    let (source, store, generation) = Source::feedback_source(&memory)?;
    let db = fixture.database();
    let owner = &fixture.coordinator.feedback;
    let api = fixture.repository().control_operations();
    let input = fixture.receiving()?;
    let dynamic = keys == ["logical-false"];
    let rule = Binding {
        point_id: 7.try_into()?,
        data_type: DataType::Boolean,
        rule: Rule {
            point_key: "point-7".into(),
            expected: if dynamic {
                Expected::Written
            } else {
                Expected::Constant {
                    value: Value::Bool(true),
                }
            },
            basis: FeedbackBasis::SourceGood,
            tolerance: None,
            require_change: false,
            stable_ms: 0,
            timeout_ms: 60_000,
        },
    };
    db.execute_raw(Statement::from_string(DatabaseBackend::Sqlite,
        "INSERT INTO point(id,device_id,name,key,type,data_type,access_mode,driver_config) VALUES(7,7,'open','point-7',1,0,2,'{}')")).await?;
    let original = serde_json::to_string(&rule)?;
    db.execute_raw(Statement::from_sql_and_values(DatabaseBackend::Sqlite,
        "INSERT INTO feedback_definition(device_id,target_kind,target_id,point_id,condition) VALUES(7,'point',7,7,?)",
        [original.clone().into()])).await?;
    for &key in keys {
        let success = matches!(key, "same-value" | "other-point" | "logical-false");
        if success || key.starts_with("gap-") {
            source.feedback_value(7, dynamic)?;
            source.feedback_value(8, false)?;
        }
        let mut launch = fixture.launch(key, false, Duration::from_secs(60));
        if dynamic {
            let target = &mut Arc::make_mut(&mut launch.registration.target_snapshot).target;
            let ResolvedControlTarget::Point { logical, wire, .. } = target else {
                return Err("expected point registration".into());
            };
            *logical = NGValue::Boolean(false).try_into()?;
            assert_eq!(wire.as_ref(), &NGValue::Boolean(true));
            launch.registration.client_request =
                sqlite::intent(&serde_json::json!({"value":false}));
        }
        let RegistrationOutcome::Created {
            operation,
            feedback,
        } = api
            .register(
                control_registration(&launch.registration, &input)?,
                fixture.coordinator.capacity(),
                &input,
            )
            .await?
        else {
            return Err("operation identity reused".into());
        };
        let id = operation.operation_id;
        let feedback = feedback.ok_or("missing registration decision")?;
        assert_eq!(feedback.len(), 1);
        assert_eq!(feedback[0].operation, id);
        assert_eq!(feedback[0].binding, rule);
        assert_eq!(feedback[0].expected, NGValue::Boolean(!dynamic));
        let stored = db
            .query_one_raw(Statement::from_sql_and_values(
                DatabaseBackend::Sqlite,
                "SELECT condition FROM operation_feedback WHERE operation_id=? AND point_id=7",
                [id.to_string().into()],
            ))
            .await?
            .ok_or("operation feedback missing")?;
        assert_eq!(stored.try_get::<String>("", "condition")?, original);
        let (baselines, prepared) = owner
            .prepare(
                id,
                Some(&feedback),
                ControlSendPhase::Operate,
                &Arc::downgrade(&store),
                generation,
                &input,
            )
            .await?;
        let prepared = prepared.ok_or("observation slot was not prepared")?;
        let slot = prepared
            .watches
            .first()
            .ok_or("missing original watch")?
            .meta
            .local_slot;
        api.record_dispatch(
            id,
            ControlOperationState::Registered,
            None,
            ControlSendPhase::Operate,
            Dispatch {
                authorization: None,
                baselines,
            },
            &input,
        )
        .await?;
        let gap = |point: i32| -> Result<(), Box<dyn Error>> {
            let pin = memory
                .reserve(memory.limit() - memory.used_bytes())
                .ok_or("feedback loss quota")?;
            assert!(store
                .apply_freshness_where(Freshness::Stale, Utc::now(), |v| v.meta.point_id == point)
                .is_err());
            assert!(store.has_pending_loss());
            drop(pin);
            store.repair_loss()?;
            Ok(())
        };
        match key {
            "lost-before-arm" => {
                interrupt(owner).await?;
                assert!(prepared.arm().is_err());
            }
            "lost-after-arm" | "live-successor" => {
                prepared.arm()?;
                assert!(store.holds_feedback(id, slot));
                if key == "lost-after-arm" {
                    interrupt(owner).await?;
                } else {
                    fixture.coordinator.shutdown().await?;
                }
            }
            "gap-before-arm" => {
                gap(7)?;
                source.feedback_value(7, false)?;
                assert!(
                    prepared.arm().is_err(),
                    "same value hid lost pre-dispatch feedback"
                );
            }
            "gap-after-arm" => {
                prepared.arm()?;
                assert!(store.holds_feedback(id, slot));
                gap(7)?;
                source.feedback_value(7, true)?;
            }
            "logical-false" | "same-value" | "other-point" => {
                if key == "other-point" {
                    gap(8)?;
                }
                source.feedback_value(7, dynamic)?;
                prepared.arm()?;
                assert!(store.holds_feedback(id, slot));
                source.feedback_value(7, !dynamic)?;
            }
            _ => return Err("unexpected feedback case".into()),
        }
        timeout(Duration::from_secs(3),async {
            loop {
                let state=db.query_one_raw(Statement::from_sql_and_values(DatabaseBackend::Sqlite,
                    "SELECT verdict,observation,
                     EXISTS(SELECT 1 FROM control_operation_occupancy c WHERE c.operation_id=f.operation_id) AS occupied
                     FROM operation_feedback f WHERE operation_id=? AND point_id=7",[id.to_string().into()])).await?
                     .ok_or("lost feedback ledger")?;
                assert!(state.try_get::<bool>("","occupied")?);
                let verdict=state.try_get::<String>("","verdict")?;
                if let Some(proof)=state.try_get::<Option<String>>("","observation")? {
                    assert_eq!(verdict,if success {"satisfied"}else{"uncertain"},"{key} {proof}");
                    if key=="gap-after-arm"{assert!(proof.contains("source_observation_gap"),"{proof}");}
                    if success{assert!(proof.contains("new_matching_production_observation"),"{proof}");}
                    return Ok::<_,Box<dyn Error>>(());
                }
                task::yield_now().await;
            }
        }).await??;
        assert!(!store.holds_feedback(id, slot));
    }
    fixture.coordinator.shutdown().await?;
    Ok(())
}
