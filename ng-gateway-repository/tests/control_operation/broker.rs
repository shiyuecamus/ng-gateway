//! Independent SQL observations of broker receipts and atomic control admission.

use super::{
    database, execute, limits, number, operation, request, ControlError, RegistrationOutcome,
};
use chrono::{Duration, Utc};
use ng_gateway_domain::{domain::control::BrokerDelivery, settings::BrokerLimits};
use ng_gateway_models::broker::{BrokerPosition, BrokerRecord, IngressReceipt, Refusal};
use ng_gateway_test_support::sqlite::{control_registration, InstalledSqlite};
use sea_orm::{ConnectionTrait, DatabaseBackend, DatabaseConnection, Statement};
use std::{error::Error, sync::Arc};
use uuid::Uuid;

type TestResult = Result<(), Box<dyn Error>>;

fn source(offset: i64) -> Result<BrokerDelivery, Box<dyn Error>> {
    Ok(BrokerDelivery {
        app: 42.try_into()?,
        revision: 9_u64.try_into()?,
        issued_at: Some(Utc::now()),
        record: BrokerRecord {
            position: BrokerPosition::Kafka {
                group: "test-consumer".into(),
                topic: "inbound".into(),
                partition: 1,
                offset,
            },
            digest: [0x51; 32].into(),
            length: 123,
        },
        limits: BrokerLimits::default(),
    })
}

#[tokio::test]
async fn receipt_failure_rolls_back_every_registration_owner_and_replay_reuses_it() -> TestResult {
    let fixture = database().await?;
    let db = fixture.connection();
    let api = fixture.installed.control_operations();
    let input = &fixture.receiving;
    let mut command = request("stable-command", "contact-4");
    command.scope = "control".into();
    let mut delivery = source(17)?;
    command.broker = Some(Arc::new(delivery.clone()));
    execute(
        &db,
        "CREATE TRIGGER reject_ingress BEFORE INSERT ON broker_ingress
        BEGIN SELECT RAISE(ABORT,'receipt fault'); END",
    )
    .await?;
    assert!(api
        .register(control_registration(&command, input)?, &limits(), input)
        .await
        .is_err());
    for table in [
        "broker_ingress",
        "control_operation",
        "control_operation_occupancy",
        "control_operation_event",
    ] {
        assert_eq!(
            number(&db, &format!("SELECT count(*) AS n FROM {table}"), "n").await?,
            0
        );
    }
    execute(&db, "DROP TRIGGER reject_ingress").await?;
    let first = operation(
        api.register(control_registration(&command, input)?, &limits(), input)
            .await?,
    );
    let original = first.operation_id;
    // Simulate loss between SQLite COMMIT and the broker commit. The original
    // delivery and a new offset carrying the same intent share one operation.
    command.operation_id = Uuid::new_v4().try_into()?;
    let replay = api
        .register(control_registration(&command, input)?, &limits(), input)
        .await?;
    assert!(matches!(replay, RegistrationOutcome::Existing(value) if value.operation_id==original));
    delivery = source(18)?;
    api.link_redelivery(&delivery, &first).await?;
    delivery.record.digest = [0xee; 32].into();
    assert!(matches!(
        api.link_redelivery(&delivery, &first).await,
        Err(ControlError::IdempotencyConflict)
    ));
    assert_eq!(
        number(&db, "SELECT COUNT(*) AS n FROM control_operation", "n").await?,
        1
    );
    let proof = db.query_one_raw(Statement::from_sql_and_values(DatabaseBackend::Sqlite,
        "SELECT COUNT(*) AS n, SUM(attempts) AS attempts, SUM(json_extract(position,'$.offset')) AS offsets
         FROM broker_ingress WHERE application_id=42 AND app_revision=9 AND operation_id=?",
         [original.to_string().into()])).await?.ok_or("broker proof missing")?;
    assert_eq!(proof.try_get::<i64>("", "n")?, 2);
    assert_eq!(proof.try_get::<i64>("", "attempts")?, 3);
    assert_eq!(proof.try_get::<i64>("", "offsets")?, 35);
    assert!(execute(&db, "UPDATE broker_ingress SET payload_bytes=0")
        .await
        .is_err());
    assert_eq!(
        number(
            &db,
            "SELECT records FROM broker_ingress_usage WHERE refusals=0",
            "records"
        )
        .await?,
        2
    );
    fixture.close().await?;
    Ok(())
}

#[tokio::test]
async fn malformed_isolation_cannot_consume_control_capacity_or_erase_unknown_results() -> TestResult
{
    let fixture = database().await?;
    let db = fixture.connection();
    let api = fixture.installed.control_operations();
    let input = &fixture.receiving;
    let mut message = source(10)?;
    message.limits.refusals = 1;
    message.limits.redeliveries = 1;
    let quarantine = api
        .reject_delivery(&message, Refusal::Malformed, None)
        .await?;
    assert!(matches!(quarantine, IngressReceipt::InvalidPayload(_)));
    assert_eq!(
        api.reject_delivery(&message, Refusal::Malformed, None)
            .await?,
        quarantine
    );
    assert_eq!(
        api.reject_delivery(&message, Refusal::Malformed, None)
            .await?,
        quarantine
    );
    assert_eq!(
        number(&db, "SELECT attempts AS n FROM broker_ingress", "n").await?,
        2
    );
    message.record.position = source(11)?.record.position;
    assert!(matches!(
        api.reject_delivery(&message, Refusal::MissingBusinessKey, None)
            .await,
        Err(ControlError::CapacityExhausted)
    ));
    let mut command = request("unexpired", "object-10");
    command.scope = "control".into();
    let mut expired = message.clone();
    expired.issued_at = Some(Utc::now() - Duration::days(30));
    command.broker = Some(Arc::new(expired));
    assert!(api
        .register(control_registration(&command, input)?, &limits(), input)
        .await
        .is_err());
    assert_eq!(
        number(&db, "SELECT COUNT(*) AS n FROM control_operation", "n").await?,
        0
    );
    command.broker = Some(Arc::new(message));
    let admitted = api
        .register(control_registration(&command, input)?, &limits(), input)
        .await?;
    assert!(matches!(admitted, RegistrationOutcome::Created { .. }));
    assert_eq!(
        number(&db, "SELECT COUNT(*) AS n FROM broker_ingress", "n").await?,
        2
    );
    assert_eq!(
        number(
            &db,
            "SELECT COUNT(*) AS n FROM control_operation_occupancy",
            "n"
        )
        .await?,
        1
    );
    fixture.close().await?;
    Ok(())
}

#[tokio::test]
async fn mqtt_packet_id_reuse_and_pulsar_batch_positions_remain_distinct() -> TestResult {
    let fixture = database().await?;
    let api = fixture.installed.control_operations();
    let mut source = source(0)?;
    source.record.position = BrokerPosition::ThingsBoard {
        session: "gateway-1".into(),
        topic: "v1/gateway/rpc".into(),
        packet_id: 7.try_into()?,
    };
    let first = api
        .reject_delivery(&source, Refusal::InvalidControl, None)
        .await?;
    source.record.digest = [0x52; 32].into();
    let second = api
        .reject_delivery(&source, Refusal::InvalidControl, None)
        .await?;
    assert_ne!(first, second);
    for index in [0, 1] {
        source.record.position = BrokerPosition::Pulsar {
            subscription: "gateway".into(),
            topic: "persistent://public/default/line-partition-1".into(),
            ledger: 77,
            entry: 21,
            partition: Some(1),
            batch_index: Some(index),
        };
        assert!(matches!(
            api.reject_delivery(&source, Refusal::InvalidControl, None)
                .await?,
            IngressReceipt::Rejected(_)
        ));
    }
    assert_eq!(
        number(
            &fixture.connection(),
            "SELECT count(*) AS n FROM broker_ingress",
            "n"
        )
        .await?,
        4
    );
    fixture.close().await?;
    Ok(())
}

async fn expired_rows(
    db: &DatabaseConnection,
    operation: Option<String>,
    count: usize,
    first: u128,
    retained: i64,
) -> TestResult {
    for n in 0..count {
        let position = format!(
            r#"{{"protocol":"kafka","group":"prior","topic":"old","partition":1,"offset":{}}}"#,
            first + n as u128
        );
        db.execute_raw(Statement::from_sql_and_values(DatabaseBackend::Sqlite,
            "INSERT INTO broker_ingress(receipt_id,application_id,app_revision,position,payload_digest,
              payload_bytes,operation_id,refusal,attempts,accepted_ms,expires_ms,retained_bytes)
             VALUES(?,42,9,?,?,8,?,?,1,1,?,?)",[
             Uuid::from_u128(first+n as u128).to_string().into(),position.into(),"a".repeat(64).into(),
             operation.clone().into(),operation.is_none().then_some("malformed").into(),
             i64::try_from(first+n as u128)?.into(),retained.into()])).await?;
    }
    Ok(())
}

#[tokio::test]
async fn broker_reclaim_each_pool_progresses_past_sixteen_older_foreign_receipts() -> TestResult {
    let mut failures = Vec::new();
    for refusals in [false, true] {
        for count in [0_usize, 15, 16, 17] {
            let fixture = database().await?;
            let db = fixture.connection();
            let api = fixture.installed.control_operations();
            let input = &fixture.receiving;
            let old = request("original-owner", "original-owner");
            let id = operation(
                api.register(control_registration(&old, input)?, &limits(), input)
                    .await?,
            )
            .operation_id;
            expired_rows(&db, refusals.then(|| id.to_string()), count, 100, 512).await?;
            expired_rows(&db, (!refusals).then(|| id.to_string()), 1, 500, 512).await?;
            let mut source = source(1234)?;
            if refusals {
                source.limits.refusals = 1;
            } else {
                source.limits.registrations = 1;
            }
            let mut command = request("fresh-key", "fresh-target");
            command.scope = "control".into();
            command.broker = Some(Arc::new(source.clone()));
            let mut succeeded = false;
            for _ in 0..3 {
                let result = if refusals {
                    api.reject_delivery(&source, Refusal::Malformed, None)
                        .await
                        .map(|_| ())
                } else {
                    api.register(control_registration(&command, input)?, &limits(), input)
                        .await
                        .map(|_| ())
                };
                match result {
                    Ok(()) => {
                        succeeded = true;
                        break;
                    }
                    Err(ControlError::CapacityExhausted) => {
                        for table in [
                            "control_operation",
                            "control_operation_occupancy",
                            "control_operation_event",
                        ] {
                            assert_eq!(
                                number(&db, &format!("SELECT count(*) AS n FROM {table}"), "n")
                                    .await?,
                                1
                            );
                        }
                    }
                    Err(error) => return Err(error.into()),
                }
            }
            let left = number(
                &db,
                "SELECT count(*) AS n FROM broker_ingress WHERE expires_ms<=600",
                "n",
            )
            .await?;
            if !succeeded {
                failures.push((refusals, count, left));
            }
            assert_eq!(number(&db,&format!("SELECT count(*) AS n FROM control_operation_occupancy WHERE operation_id='{id}'"),"n").await?,1);
            fixture.close().await?;
        }
    }
    assert!(
        failures.is_empty(),
        "receipt recovery stopped making progress: {failures:?}"
    );
    Ok(())
}

#[tokio::test]
async fn broker_reclaim_byte_pressure_is_durable_across_rejected_admissions_and_restart(
) -> TestResult {
    let fixture = database().await?;
    let db = fixture.connection();
    let input = &fixture.receiving;
    let api = fixture.installed.control_operations();
    let mut old = request("occupied-target", "occupied-target");
    old.scope = "control".into();
    let id = operation(
        api.register(control_registration(&old, input)?, &limits(), input)
            .await?,
    )
    .operation_id;
    expired_rows(&db, Some(id.to_string()), 35, 100, 512).await?;
    expired_rows(&db, None, 35, 1000, 512).await?;
    let mut delivery = source(600)?;
    delivery.limits.registration_bytes = 512;
    delivery.limits.refusal_bytes = 512;
    let mut fresh = request("second-owner", "another-target");
    fresh.scope = "control".into();
    fresh.broker = Some(Arc::new(delivery.clone()));
    assert!(matches!(
        api.register(control_registration(&fresh, input)?, &limits(), input)
            .await,
        Err(ControlError::CapacityExhausted)
    ));
    assert_eq!(
        number(
            &db,
            "SELECT records FROM broker_ingress_usage WHERE refusals=0",
            "records"
        )
        .await?,
        19
    );
    assert_eq!(
        number(
            &db,
            "SELECT records FROM broker_ingress_usage WHERE refusals=1",
            "records"
        )
        .await?,
        35
    );
    assert!(matches!(
        api.reject_delivery(&source_with_limit(700)?, Refusal::Malformed, None)
            .await,
        Err(ControlError::CapacityExhausted)
    ));
    assert_eq!(
        number(
            &db,
            "SELECT records FROM broker_ingress_usage WHERE refusals=1",
            "records"
        )
        .await?,
        19
    );
    assert_eq!(
        number(
            &db,
            "SELECT count(*) AS n FROM control_operation_event",
            "n"
        )
        .await?,
        1
    );
    assert_eq!(
        number(&db, "SELECT count(*) AS n FROM operation_feedback", "n").await?,
        0
    );
    let path = fixture.directory().path().join("control.db");
    drop(api);
    fixture.close().await?;
    let (reopened, observer) = InstalledSqlite::open_at_with_pool(&path).await?;
    let api = reopened.control_operations();
    assert!(matches!(
        api.register(control_registration(&fresh, input)?, &limits(), input)
            .await,
        Err(ControlError::CapacityExhausted)
    ));
    assert_eq!(
        number(
            &observer,
            "SELECT records FROM broker_ingress_usage WHERE refusals=0",
            "records"
        )
        .await?,
        3
    );
    let first = control_registration(&fresh, input)?;
    let mut duplicate = fresh.clone();
    duplicate.operation_id = Uuid::new_v4().try_into()?;
    let second = control_registration(&duplicate, input)?;
    let bounds = limits();
    let (left, right) = tokio::join!(
        api.register(first, &bounds, input),
        api.register(second, &bounds, input)
    );
    assert_eq!(
        operation(left?).operation_id,
        operation(right?).operation_id
    );
    let refused = source_with_limit(700)?;
    assert!(matches!(
        api.reject_delivery(&refused, Refusal::Malformed, None)
            .await,
        Err(ControlError::CapacityExhausted)
    ));
    assert!(matches!(
        api.reject_delivery(&refused, Refusal::Malformed, None)
            .await?,
        IngressReceipt::InvalidPayload(_)
    ));
    assert_eq!(
        number(
            &observer,
            "SELECT count(*) AS n FROM broker_ingress WHERE expires_ms<5000",
            "n"
        )
        .await?,
        0
    );
    assert_eq!(
        number(
            &observer,
            "SELECT count(*) AS n FROM control_operation",
            "n"
        )
        .await?,
        2
    );
    assert_eq!(
        number(
            &observer,
            "SELECT count(*) AS n FROM control_operation_occupancy",
            "n"
        )
        .await?,
        2
    );
    assert_eq!(number(&observer,"SELECT count(*) AS n FROM broker_ingress_usage WHERE records=1 AND retained_bytes<=512","n").await?,2);
    observer.close().await?;
    reopened.close().await?;
    Ok(())
}

fn source_with_limit(offset: i64) -> Result<BrokerDelivery, Box<dyn Error>> {
    let mut record = source(offset)?;
    record.limits.refusal_bytes = 512;
    Ok(record)
}

/// Losing the network ACK after the last counted redelivery cannot erase
/// an already durable fact or create another physical dispatch authority.
#[tokio::test]
async fn lost_ack_after_the_counter_ceiling_returns_the_same_proof_on_restart() -> TestResult {
    let fixture = database().await?;
    let input = &fixture.receiving;
    let api = fixture.installed.control_operations();
    let mut denied = source(21)?;
    denied.limits.redeliveries = 1;
    let mut accepted = source(22)?;
    accepted.limits.redeliveries = 1;
    let mut command = request("wire-intent", "relay");
    command.scope = "control".into();
    command.broker = Some(Arc::new(accepted));
    let first = api
        .reject_delivery(&denied, Refusal::Malformed, None)
        .await?;
    assert_eq!(
        first,
        api.reject_delivery(&denied, Refusal::Malformed, None)
            .await?
    );
    let original = operation(
        api.register(control_registration(&command, input)?, &limits(), input)
            .await?,
    )
    .operation_id;
    command.operation_id = Uuid::new_v4().try_into()?;
    assert_eq!(
        original,
        operation(
            api.register(control_registration(&command, input)?, &limits(), input)
                .await?
        )
        .operation_id
    );
    let path = fixture.directory().path().join("control.db");
    drop(api);
    fixture.close().await?;
    let (repo, db) = InstalledSqlite::open_at_with_pool(&path).await?;
    let api = repo.control_operations();
    execute(&db,"CREATE TRIGGER cap_no_mutation BEFORE UPDATE ON broker_ingress BEGIN SELECT RAISE(ABORT,'saturated proof was rewritten'); END").await?;
    let rejected = api.reject_delivery(&denied, Refusal::Malformed, None).await;
    let replay = api
        .register(control_registration(&command, input)?, &limits(), input)
        .await;
    assert_eq!(first, rejected?);
    assert_eq!(original, operation(replay?).operation_id);
    denied.record.digest = [0x52; 32].into();
    assert!(matches!(
        api.reject_delivery(&denied, Refusal::Malformed, None).await,
        Err(ControlError::IdempotencyConflict)
    ));
    for (table, n) in [
        ("control_operation", 1),
        ("control_operation_occupancy", 1),
        ("control_operation_event", 1),
        ("broker_ingress", 2),
    ] {
        assert_eq!(
            number(&db, &format!("SELECT COUNT(*) AS n FROM {table}"), "n").await?,
            n
        );
    }
    assert_eq!(
        number(&db, "SELECT SUM(attempts) AS n FROM broker_ingress", "n").await?,
        4
    );
    assert!(matches!(
        api.reject_delivery(&source(23)?, Refusal::Malformed, None)
            .await?,
        IngressReceipt::InvalidPayload(_)
    ));
    db.close().await?;
    repo.close().await?;
    Ok(())
}

#[tokio::test]
async fn refused_business_key_cannot_turn_into_an_operation_after_grant_restart_or_repartition(
) -> TestResult {
    let fixture = database().await?;
    let db = fixture.connection();
    let api = fixture.installed.control_operations();
    let input = &fixture.receiving;
    let original = source(711)?;
    let mut attempt = request("denied-before-grant", "switch");
    attempt.scope = "control".into();
    let key = &attempt.idempotency_key;
    let receipt = api
        .reject_delivery(&original, Refusal::PermissionDenied, Some(key))
        .await?;
    assert!(matches!(receipt, IngressReceipt::Rejected(_)));
    assert_eq!(
        api.reject_delivery(&original, Refusal::PermissionDenied, Some(key))
            .await?,
        receipt
    );
    assert!(api
        .reject_delivery(&source(712)?, Refusal::PermissionDenied, None)
        .await
        .is_err());
    assert_eq!(number(&db,"SELECT count(*) n FROM broker_ingress WHERE refusal='permission_denied' AND operation_id IS NULL AND length(denied_key)=32 AND retained_bytes>=length(CAST(position AS BLOB))+288","n").await?,1);
    for assignment in [
        "denied_key=NULL",
        "denied_key=zeroblob(32)",
        "application_id=43",
    ] {
        assert!(execute(
            &db,
            &format!("UPDATE broker_ingress SET attempts=attempts+1,{assignment}")
        )
        .await
        .is_err());
    }
    let path = fixture.directory().path().join("control.db");
    drop(api);
    fixture.close().await?;
    let (reopened, observer) = InstalledSqlite::open_at_with_pool(&path).await?;
    let api = reopened.control_operations();
    let mut next = source(712)?;
    next.revision = 10u64.try_into()?;
    next.record.digest = [0x07; 32].into();
    for delivery in [&original, &next] {
        attempt.broker = Some(Arc::new(delivery.clone()));
        let outcome = api
            .register(control_registration(&attempt, input)?, &limits(), input)
            .await;
        assert!(matches!(
            outcome,
            Err(ControlError::PreviouslyRefused(Refusal::PermissionDenied))
        ));
    }
    assert_eq!(
        api.reject_delivery(&original, Refusal::PermissionDenied, Some(key))
            .await?,
        receipt
    );
    for table in [
        "control_operation",
        "control_operation_occupancy",
        "control_operation_event",
        "operation_feedback",
    ] {
        assert_eq!(
            number(&observer, &format!("SELECT count(*) n FROM {table}"), "n").await?,
            0
        );
    }
    let mut fresh = request("distinct-after-grant", "switch");
    fresh.scope = "control".into();
    fresh.broker = Some(Arc::new(next));
    let positive = api
        .register(control_registration(&fresh, input)?, &limits(), input)
        .await?;
    assert!(matches!(positive, RegistrationOutcome::Created { .. }));
    assert_eq!(
        number(&observer, "SELECT count(*) n FROM control_operation", "n").await?,
        1
    );
    assert_eq!(
        number(
            &observer,
            "SELECT count(*) n FROM control_operation_occupancy",
            "n"
        )
        .await?,
        1
    );
    drop(api);
    drop(observer);
    reopened.close().await?;
    Ok(())
}
