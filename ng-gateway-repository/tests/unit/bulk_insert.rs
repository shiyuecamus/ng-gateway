//! Actual SQLite bulk mutations use explicit transactions and exact declared footprints.

use crate::{
    channel_configuration::{identifiers::TopologyIds, projection::Draft},
    configuration_change::{load_channels, ConfigurationMutation},
    control_operation::feedback::PendingCursor,
    persistence::{
        action::{
            self, ActiveModel as ActionActiveModel, Column as ActionColumn, Entity as ActionEntity,
        },
        begin_writer,
        channel::Entity as ChannelEntity,
        device::{ActiveModel, Column, Entity},
        integer_enum::{AccessMode, DataPointType, DataType, Status},
        point::{
            ActiveModel as PointActiveModel, Column as PointColumn, Entity as PointEntity,
            Model as PointModel,
        },
        topology::{Batch, Edit},
    },
    registration_database,
    writer::{WriteAdmission, WriteClass, WriteCommand, WriteCommit},
};
use async_trait::async_trait;
use chrono::Utc;
use futures_util::future::join_all;
use ng_gateway_domain::{
    domain::{
        action::{self as domain_action, NewAction, UpdateAction},
        configuration::ConfigurationChange,
        control::feedback::{Baseline, Dispatch, Verdict},
    },
    error::{
        storage::{StorageError, WriterError},
        NGError, NGResult, StorageResult,
    },
    json_copy,
    settings::ControlSettings,
};
use ng_gateway_models::control::{
    method::ActionTarget, phase::ControlSendPhase as Phase, state::ControlOperationState as State,
};
use ng_gateway_sdk::sdk;
use ng_gateway_test_support::sqlite::{control_registration, database_cause, InstalledSqlite};
use sea_orm::{
    ActiveValue::Set, ColumnTrait, ConnectOptions, ConnectionTrait, Database, DatabaseBackend,
    DatabaseConnection, DatabaseTransaction, DbErr, EntityTrait, PaginatorTrait, QueryFilter,
    QueryOrder, QuerySelect, RuntimeErr, Statement, TransactionTrait, TryIntoModel,
};
use serde_json::{value::to_raw_value, Value};
use std::{
    error::Error as StdError,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};
use tokio::sync::oneshot::{self, Sender};

type TestResult = Result<(), Box<dyn StdError>>;

/// A fresh boot schema exercises the real foreign keys, defaults and JSON conversions.
async fn database() -> Result<(InstalledSqlite, DatabaseConnection), Box<dyn StdError>> {
    let installed = InstalledSqlite::new().await?;
    let mut options = ConnectOptions::new(installed.url());
    options.max_connections(1);
    let db = Database::connect(options).await?;
    db.execute_raw(Statement::from_string(
        DatabaseBackend::Sqlite,
        "PRAGMA foreign_keys=ON",
    ))
    .await?;
    db.execute_raw(Statement::from_sql_and_values(
        DatabaseBackend::Sqlite,
        "INSERT INTO driver(id,name,driver_type,source,version,boot_contract,sdk_version,os_type,os_arch,size,path,checksum,metadata) VALUES(1,'fixture','fixture',0,'1.0.0',?,?,2,1,1,'/fixture/driver',?,'{}')",
        [sdk::SDK_BOOT_CONTRACT.into(), sdk::SDK_VERSION.into(), "a".repeat(64).into()],
    )).await?;
    db.execute_raw(Statement::from_string(
        DatabaseBackend::Sqlite,
        "INSERT INTO channel(id,driver_id,name,connection_policy,driver_config) VALUES(1,1,'fixture','{}','{}')",
    )).await?;
    Ok((installed, db))
}

/// Explicit fixture identity avoids relying on unspecified SQLite RETURNING row order.
fn device_row(index: i32, base: i32) -> ActiveModel {
    ActiveModel {
        id: Set(base + index),
        channel_id: Set(1),
        device_name: Set(format!("device-{base}-{index}")),
        device_type: Set("fixture".into()),
        status: Set(Status::Enabled),
        driver_config: Set(Some(serde_json::json!({"index": index}))),
    }
}

/// Every entity crosses multiple batches and its stored identity/content remain exact.
#[tokio::test]
async fn empty_and_multi_batch_mutations_preserve_exact_stored_content() -> TestResult {
    let (_installed, db) = database().await?;
    let transaction = db.begin().await?;
    assert_eq!(
        batch(&transaction)
            .await?
            .insert(Vec::<ActiveModel>::new())
            .await?,
        0
    );
    assert_eq!(
        batch(&transaction)
            .await?
            .insert(Vec::<PointActiveModel>::new())
            .await?,
        0
    );
    assert_eq!(
        batch(&transaction)
            .await?
            .insert(Vec::<ActionActiveModel>::new())
            .await?,
        0
    );
    let devices = (0..201).map(|index| device_row(index, 1_000)).collect();
    assert_eq!(batch(&transaction).await?.insert(devices).await?, 201);
    let points = (0..201)
        .map(|index| {
            let mut model = PointActiveModel {
                id: Set(2_000 + index),
                device_id: Set(1_000 + index),
                name: Set(format!("point-{index}")),
                key: Set(format!("key-{index}")),
                r#type: Set(DataPointType::Telemetry),
                data_type: Set(DataType::Int32),
                access_mode: Set(AccessMode::ReadWrite),
                transform_negate: Set(false),
                driver_config: Set(serde_json::json!({"index": index})),
                ..Default::default()
            };
            // SeaORM2 admits rows with different column sets; omitted nullable data remains NULL.
            if index % 2 != 0 {
                model.unit = Set(Some("A".into()));
            }
            model
        })
        .collect();
    assert_eq!(batch(&transaction).await?.insert(points).await?, 201);
    let actions = (0..201)
        .map(|index| ActionActiveModel {
            target: Set(action::Target(ActionTarget::Parameters)),
            id: Set(3_000 + index),
            device_id: Set(1_000 + index),
            name: Set(format!("action-{index}")),
            command: Set(format!("set-{index}")),
            inputs: Set(action::Parameters(Vec::new())),
        })
        .collect();
    assert_eq!(batch(&transaction).await?.insert(actions).await?, 201);
    transaction.commit().await?;
    for index in 0..201 {
        let device = Entity::find_by_id(1_000 + index)
            .one(&db)
            .await?
            .ok_or("missing exact device identity")?;
        assert_eq!(device.device_name, format!("device-1000-{index}"));
        assert_eq!(
            device.driver_config,
            Some(serde_json::json!({"index": index}))
        );
        let point = PointEntity::find_by_id(2_000 + index)
            .one(&db)
            .await?
            .ok_or("missing exact point identity")?;
        assert_eq!(point.device_id, device.id);
        assert_eq!(point.key, format!("key-{index}"));
        assert_eq!(
            point.unit,
            if index % 2 != 0 {
                Some("A".into())
            } else {
                None
            }
        );
        assert_eq!(point.driver_config, serde_json::json!({"index": index}));
        let action = ActionEntity::find_by_id(3_000 + index)
            .one(&db)
            .await?
            .ok_or("missing exact action identity")?;
        assert_eq!(action.device_id, device.id);
        assert_eq!(action.command, format!("set-{index}"));
        assert!(action.inputs.0.is_empty());
    }
    Ok(())
}

/// An ignored row after a successful batch fails the original footprint and all rows roll back.
#[tokio::test]
async fn ignored_row_rejects_the_footprint_and_rolls_back_prior_batches() -> TestResult {
    let (_installed, db) = database().await?;
    let transaction = db.begin().await?;
    transaction.execute_raw(Statement::from_string(
        DatabaseBackend::Sqlite,
        "CREATE TRIGGER ignored_bulk BEFORE INSERT ON device WHEN NEW.device_name='ignored' BEGIN SELECT RAISE(IGNORE); END",
    )).await?;
    let rows = (0..201)
        .map(|index| {
            let mut row = device_row(index, 10_000);
            if index == 150 {
                row.device_name = Set("ignored".into());
            }
            row
        })
        .collect();
    let error = batch(&transaction)
        .await?
        .insert(rows)
        .await
        .expect_err("an ignored declared row cannot be accepted as a complete mutation");
    match error {
        StorageError::UnexpectedMutationCount {
            entity,
            expected,
            affected,
        } => {
            assert_eq!(entity, "device");
            assert_eq!(expected, affected + 1);
        }
        error => return Err(format!("wrong mutation failure: {error}").into()),
    }
    let partial = Entity::find()
        .filter(Column::Id.between(10_000, 10_200))
        .count(&transaction)
        .await?;
    assert!(partial > 0 && partial < 201);
    transaction.rollback().await?;
    let retained = Entity::find()
        .filter(Column::Id.between(10_000, 10_200))
        .count(&db)
        .await?;
    assert_eq!(retained, 0);
    Ok(())
}

async fn stored_action_fields(
    db: &impl ConnectionTrait,
) -> Result<(i32, String, String), Box<dyn StdError>> {
    let row = db
        .query_one_raw(Statement::from_string(
            DatabaseBackend::Sqlite,
            "SELECT id,command,inputs FROM action",
        ))
        .await?
        .ok_or("missing configuration action")?;
    Ok((
        row.try_get("", "id")?,
        row.try_get("", "command")?,
        row.try_get("", "inputs")?,
    ))
}

/// Use the installed schema and the same transaction owner as action configuration.
#[tokio::test]
async fn action_json_survives_transaction() -> TestResult {
    let (_installed, db) = database().await?;
    let transaction = db.begin().await?;
    assert_eq!(
        batch(&transaction)
            .await?
            .insert(vec![device_row(0, 1_000)])
            .await?,
        1
    );
    let action = serde_json::from_str::<NewAction>(
        r#"{"deviceId":1000,"name":"fixture","command":"before","target":{"kind":"parameters"},"inputs":[{"name":"Z","key":"z","dataType":7,"required":true,"defaultValue":"9007199254740993","driverConfig":{"x":1}},{"name":"A","key":"a","dataType":5,"required":false,"defaultValue":null,"minValue":-1.25,"transformNegate":true,"driverConfig":null}]}"#,
    )?;
    stage(
        ConfigurationChange::CreateActions(vec![action]),
        &transaction,
    )
    .await?;
    let initial = stored_action_fields(&transaction).await?;
    let id = initial.0;
    assert!(id > 0);
    assert_eq!(initial.1, "before");
    let expected = concat!(
        r#"[{"name":"Z","key":"z","dataType":7,"required":true,"defaultValue":"9007199254740993","maxValue":null,"minValue":null,"transformDataType":null,"transformScale":null,"transformOffset":null,"transformNegate":false,"driverConfig":{"x":1}},"#,
        r#"{"name":"A","key":"a","dataType":5,"required":false,"defaultValue":null,"maxValue":null,"minValue":-1.25,"transformDataType":null,"transformScale":null,"transformOffset":null,"transformNegate":true,"driverConfig":null}]"#,
    );
    // The original SeaORM wrapper converts through serde_json::Value before binding.
    let expected = serde_json::from_str::<Value>(expected)?.to_string();
    assert_eq!(initial.2, expected);
    transaction.commit().await?;

    let updated = UpdateAction {
        target: ActionTarget::Parameters,
        id,
        device_id: 1_000,
        name: "fixture".into(),
        command: "after".into(),
        inputs: domain_action::Parameters(Vec::new()),
    };
    let transaction = db.begin().await?;
    stage(
        ConfigurationChange::UpdateActions(vec![updated.clone()]),
        &transaction,
    )
    .await?;
    assert_eq!(
        stored_action_fields(&transaction).await?,
        (id, "after".into(), "[]".into())
    );
    transaction.rollback().await?;
    assert_eq!(stored_action_fields(&db).await?, initial);

    let transaction = db.begin().await?;
    stage(
        ConfigurationChange::UpdateActions(vec![updated]),
        &transaction,
    )
    .await?;
    transaction.commit().await?;
    assert_eq!(
        stored_action_fields(&db).await?,
        (id, "after".into(), "[]".into())
    );
    Ok(())
}

async fn action_ids(db: &impl ConnectionTrait) -> StorageResult<Vec<i32>> {
    ActionEntity::find()
        .select_only()
        .column(ActionColumn::Id)
        .order_by_asc(ActionColumn::Id)
        .into_tuple::<i32>()
        .all(db)
        .await
        .map_err(StorageError::database)
}

/// Exercise all three original deletion commands inside their actual writer transaction.
#[tokio::test]
async fn action_deletes_roll_back() -> TestResult {
    struct Case {
        change: fn() -> ConfigurationChange,
        count: i32,
        trigger: &'static str,
        cause: &'static str,
        keeps_last_target: bool,
        keeps_device: bool,
        keeps_channel: bool,
    }

    let cases = [
        Case {
            change: || ConfigurationChange::DeleteActions((3000..=3900).collect()),
            count: 901,
            trigger: "CREATE TRIGGER late_action_chunk BEFORE DELETE ON action
                      WHEN OLD.id = 3900 BEGIN SELECT RAISE(ABORT, 'late action chunk'); END",
            cause: "late action chunk",
            keeps_last_target: true,
            keeps_device: true,
            keeps_channel: true,
        },
        Case {
            change: || ConfigurationChange::DeleteDevices(vec![1000]),
            count: 1,
            trigger: "CREATE TRIGGER late_action_device BEFORE DELETE ON device
                      WHEN OLD.id = 1000 BEGIN
                        SELECT CASE WHEN EXISTS(SELECT 1 FROM action WHERE device_id = OLD.id)
                          THEN RAISE(ABORT, 'action deletion was not first') END;
                        SELECT RAISE(ABORT, 'late action device');
                      END",
            cause: "late action device",
            keeps_last_target: false,
            keeps_device: false,
            keeps_channel: true,
        },
        Case {
            change: || ConfigurationChange::DeleteChannel(1),
            count: 1,
            trigger: "CREATE TRIGGER late_action_channel BEFORE DELETE ON channel
                      WHEN OLD.id = 1 BEGIN SELECT RAISE(ABORT, 'late action channel'); END",
            cause: "late action channel",
            keeps_last_target: false,
            keeps_device: false,
            keeps_channel: false,
        },
    ];

    for case in cases {
        let (_installed, db) = database().await?;
        let setup = db.begin().await?;
        setup
            .execute_raw(Statement::from_string(
                DatabaseBackend::Sqlite,
                "INSERT INTO channel(id,driver_id,name,connection_policy,driver_config)
                 VALUES(2,1,'outside','{}','{}')",
            ))
            .await?;
        let target = device_row(0, 1000);
        let outside = ActiveModel {
            channel_id: Set(2),
            ..device_row(0, 1001)
        };
        assert_eq!(batch(&setup).await?.insert(vec![target, outside]).await?, 2);
        let mut actions: Vec<_> = (3000..3000 + case.count)
            .map(|id| ActionActiveModel {
                target: Set(action::Target(ActionTarget::Parameters)),
                id: Set(id),
                device_id: Set(1000),
                name: Set(format!("action-{id}")),
                command: Set(format!("command-{id}")),
                inputs: Set(action::Parameters(Vec::new())),
            })
            .collect();
        actions.push(ActionActiveModel {
            target: Set(action::Target(ActionTarget::Parameters)),
            id: Set(2999),
            device_id: Set(1001),
            name: Set("outside".into()),
            command: Set("outside".into()),
            inputs: Set(action::Parameters(Vec::new())),
        });
        let expected = u64::try_from(actions.len())?;
        assert_eq!(batch(&setup).await?.insert(actions).await?, expected);
        setup
            .execute_raw(Statement::from_string(
                DatabaseBackend::Sqlite,
                "CREATE TRIGGER action_children_first BEFORE DELETE ON device
                 WHEN OLD.id = 1000 AND EXISTS (SELECT 1 FROM action WHERE device_id = OLD.id)
                 BEGIN SELECT RAISE(ABORT, 'action deletion was not first'); END",
            ))
            .await?;
        setup.commit().await?;
        let before = action_ids(&db).await?;
        assert_eq!(before, (2999..3000 + case.count).collect::<Vec<_>>());

        let transaction = db.begin().await?;
        stage(ConfigurationChange::DeleteActions(Vec::new()), &transaction).await?;
        assert_eq!(action_ids(&transaction).await?, before);
        transaction
            .execute_raw(Statement::from_string(
                DatabaseBackend::Sqlite,
                case.trigger,
            ))
            .await?;
        let error = stage((case.change)(), &transaction)
            .await
            .expect_err("the original late SQLite trigger must refuse the action deletion");
        let NGError::StorageError(error) = error else {
            return Err(format!("Unexpected action deletion error: {error:?}").into());
        };
        let cause = match database_cause(&error) {
            Some(DbErr::Exec(RuntimeErr::SqlxError(cause))) => cause,
            _ => {
                return Err(format!("Unexpected SQLite operation error: {error:?}").into());
            }
        };
        assert!(cause
            .as_database_error()
            .is_some_and(
                |cause| cause.code().as_deref() == Some("1811") && cause.message() == case.cause
            ));
        let partial = if case.keeps_last_target {
            vec![2999, 3900]
        } else {
            vec![2999]
        };
        assert_eq!(action_ids(&transaction).await?, partial);
        transaction.rollback().await?;
        assert_eq!(action_ids(&db).await?, before);
        assert!(Entity::find_by_id(1000).one(&db).await?.is_some());
        assert!(ChannelEntity::find_by_id(1).one(&db).await?.is_some());

        let transaction = db.begin().await?;
        stage((case.change)(), &transaction).await?;
        transaction.commit().await?;
        assert_eq!(action_ids(&db).await?, [2999]);
        assert_eq!(
            Entity::find_by_id(1000).one(&db).await?.is_some(),
            case.keeps_device
        );
        assert_eq!(
            ChannelEntity::find_by_id(1).one(&db).await?.is_some(),
            case.keeps_channel
        );
        assert!(Entity::find_by_id(1001).one(&db).await?.is_some());
        assert!(ChannelEntity::find_by_id(2).one(&db).await?.is_some());
    }
    Ok(())
}

async fn batch(tx: &DatabaseTransaction) -> StorageResult<Batch<'_>> {
    Batch::new(tx, 4 * 1024 * 1024, 10_000).await
}

async fn stage(
    change: ConfigurationChange,
    db: &DatabaseTransaction,
) -> NGResult<ConfigurationMutation> {
    let ids = TopologyIds::projected(db, &change)
        .await
        .map_err(StorageError::database)?;
    let scope = ConfigurationMutation::affected_channels(&change, db).await?;
    let prior = load_channels(db, &scope).await?;
    let (_, rows) = Draft::from(prior).apply(&change, ids)?;
    rows.write(&batch(db).await?).await
}

fn numbered_point(index: i32) -> PointActiveModel {
    PointActiveModel {
        id: Set(100_000 + index),
        device_id: Set(1_000),
        name: Set(format!("label-{}", index % 3)),
        key: Set(format!("stable-{index}")),
        r#type: Set(DataPointType::Telemetry),
        data_type: Set(DataType::Int32),
        access_mode: Set(AccessMode::ReadWrite),
        unit: Set(Some("kPa".into())),
        transform_negate: Set(false),
        driver_config: Set(serde_json::json!({"index": index})),
        ..Default::default()
    }
}

/// A FAIL trigger leaves the affected row visible in the issuing transaction.
/// Prove that the intended mutation occurred before checking the rollback.
async fn verify_interrupted_pages(db: &DatabaseConnection, original: &[PointModel]) -> TestResult {
    let ids = original.iter().map(|row| row.id).collect::<Vec<_>>();
    for id in [ids[0], ids[ids.len() / 2], ids[ids.len() - 1]] {
        for operation in ["UPDATE OF name", "DELETE"] {
            let tx = db.begin().await?;
            let witness = format!("after {operation} of {id}");
            tx.execute_unprepared(&format!(
                "CREATE TEMP TRIGGER interrupt_point AFTER {operation} ON point WHEN OLD.id={id}
                 BEGIN SELECT RAISE(FAIL, '{witness}'); END"
            ))
            .await?;
            let page = batch(&tx).await?;
            let attempted = if operation == "DELETE" {
                page.remove(&ids, &[], &[]).await
            } else {
                let edits = original
                    .iter()
                    .map(|before| {
                        let mut next = before.clone();
                        next.name = format!("replacement-{}", before.id);
                        next.edit(before)
                    })
                    .collect();
                page.update("point", edits, Edit::<PointModel>::active)
                    .await
                    .map_err(NGError::StorageError)
            };
            let Err(NGError::StorageError(failure)) = attempted else {
                return Err(format!("did not reach {witness}: {attempted:?}").into());
            };
            let Some(DbErr::Exec(RuntimeErr::SqlxError(error))) = database_cause(&failure) else {
                return Err(format!("wrong failure at {witness}: {failure:?}").into());
            };
            assert!(error
                .as_database_error()
                .is_some_and(
                    |cause| cause.code().as_deref() == Some("1811") && cause.message() == witness
                ));
            let staged = PointEntity::find_by_id(id).one(&tx).await?;
            if operation == "DELETE" {
                assert!(staged.is_none());
            } else {
                assert_eq!(
                    staged.ok_or("missing staged point")?.name,
                    format!("replacement-{id}")
                );
            }
            tx.rollback().await?;
            let restored = PointEntity::find()
                .order_by_asc(PointColumn::Id)
                .all(db)
                .await?;
            assert!(
                restored == original,
                "changed point after rollback at {witness}"
            );
        }
    }
    Ok(())
}

async fn exercise_renames(count: i32) -> TestResult {
    let (_installed, mut db) = database().await?;
    let statements = Arc::new(AtomicUsize::new(0));
    let writes = Arc::clone(&statements);
    db.set_metric_callback(move |info| {
        let sql = &info.statement.sql;
        if sql.starts_with("INSERT INTO \"point\"")
            || sql.starts_with("WITH patch(")
            || sql.starts_with("UPDATE \"point\"")
            || sql.starts_with("DELETE FROM \"point\"")
        {
            writes.fetch_add(1, Ordering::Relaxed);
        }
    });
    let tx = db.begin().await?;
    let page = Batch::new(&tx, 8 * 1024 * 1024, 150_000).await?;
    page.insert(vec![device_row(0, 1_000)]).await?;
    let seed = (0..count).map(numbered_point).collect::<Vec<_>>();
    assert_eq!(page.insert(seed).await?, count as u64);
    tx.commit().await?;
    let rows = PointEntity::find()
        .order_by_asc(PointColumn::Id)
        .all(&db)
        .await?;
    assert_eq!(rows.len(), count as usize);
    // The small rows here fit the byte and work budgets. Each page has
    // 900 parameters, and the installed point schema has fifteen columns.
    let total = rows.len();
    let inserts = statements.swap(0, Ordering::Relaxed);
    assert!(
        (1..=total.div_ceil(900 / 15)).contains(&inserts),
        "{inserts} point inserts"
    );
    verify_interrupted_pages(&db, &rows).await?;
    statements.store(0, Ordering::Relaxed);
    let changes = rows
        .into_iter()
        .map(|prior| {
            let mut row = prior.clone();
            let n = row.id - 100_000;
            // A two-way swap followed by three-cycles. Group zero clears a
            // nullable unit and a single row is deliberately unchanged.
            if n != count - 1 {
                row.name = format!("label-{}", if n < 2 { 1 - n } else { (n + 1) % 3 });
                if n % 5 == 0 {
                    row.unit = None;
                }
            }
            row.edit(&prior)
        })
        .collect::<Vec<_>>();
    let tx = db.begin().await?;
    tx.execute_raw(Statement::from_string(DatabaseBackend::Sqlite,
        "CREATE TRIGGER unused_column BEFORE UPDATE OF device_id,key,driver_config,data_type,min_value,max_value ON point
         BEGIN SELECT RAISE(ABORT, 'unapproved SET column'); END")).await?;
    tx.execute_raw(Statement::from_string(
        DatabaseBackend::Sqlite,
        format!(
            "CREATE TRIGGER unchanged_row BEFORE UPDATE ON point WHEN old.id={}
         BEGIN SELECT RAISE(ABORT, 'unnecessary UPDATE'); END",
            99_999 + count
        ),
    ))
    .await?;
    let page = Batch::new(&tx, 8 * 1024 * 1024, 150_000).await?;
    page.update("point", changes, Edit::<PointModel>::active)
        .await?;
    tx.commit().await?;
    let verification = db
        .query_one_raw(Statement::from_string(
            DatabaseBackend::Sqlite,
            format!(
        "SELECT count(*) AS correct FROM point WHERE device_id=1000 AND key='stable-'||(id-100000)
         AND json_extract(driver_config,'$.index')=id-100000
         AND name='label-'||CASE WHEN id={last} THEN (id-100000)%3
               WHEN id=100000 THEN 1 WHEN id=100001 THEN 0 ELSE (id-99999)%3 END
         AND unit IS (CASE WHEN (id-100000)%5=0 AND id!={last} THEN NULL ELSE 'kPa' END)",
         last=99_999+count),
        ))
        .await?
        .ok_or("missing verification")?;
    assert_eq!(verification.try_get::<i32>("", "correct")?, count);
    // The unchanged last row is excluded. Each changed row binds its
    // identity and label, and each fifth row also clears its unit.
    let edited = total - 1;
    let cleared = edited.div_ceil(5);
    let pages = cleared.div_ceil(900 / 3) + (edited - cleared).div_ceil(900 / 2);
    let updates = statements.swap(0, Ordering::Relaxed);
    assert!((1..=pages).contains(&updates), "{updates} point updates");
    let tx = db.begin().await?;
    let page = batch(&tx).await?;
    let key_conflict = page
        .insert(vec![PointActiveModel {
            id: Set(400_000),
            ..numbered_point(0)
        }])
        .await;
    assert!(key_conflict.is_err(), "duplicate business key was accepted");
    tx.rollback().await?;
    let ids = (100_000..100_000 + count).collect::<Vec<_>>();
    let tx = db.begin().await?;
    batch(&tx).await?.remove(&ids, &[], &[]).await?;
    assert_eq!(PointEntity::find().count(&tx).await?, 0);
    tx.rollback().await?;
    assert_eq!(PointEntity::find().count(&db).await?, count as u64);
    statements.store(0, Ordering::Relaxed);
    let tx = db.begin().await?;
    batch(&tx).await?.remove(&ids, &[], &[]).await?;
    tx.commit().await?;
    assert_eq!(PointEntity::find().count(&db).await?, 0);
    let deletes = statements.load(Ordering::Relaxed);
    assert!(
        (1..=total.div_ceil(900)).contains(&deletes),
        "{deletes} point deletes"
    );
    db.close().await?;
    Ok(())
}

#[tokio::test]
async fn same_device_display_labels_are_not_identity_and_only_changed_columns_are_written(
) -> TestResult {
    exercise_renames(1_907).await
}

#[tokio::test]
#[ignore = "explicit file-backed 100k-row mutation profile"]
async fn file_topology_at_one_hundred_thousand_points() -> TestResult {
    exercise_renames(100_000).await
}

#[tokio::test]
async fn one_oversized_row_is_refused_before_first_sql_and_work_splits_smaller_pages() -> TestResult
{
    let (_installed, db) = database().await?;
    let tx = db.begin().await?;
    let small = Batch::new(&tx, 128, 2).await?;
    let mut huge = device_row(0, 1_000);
    huge.device_type = Set("大".repeat(512));
    assert!(matches!(
        small.insert(vec![huge]).await,
        Err(StorageError::Writer(WriterError::TooLarge))
    ));
    assert_eq!(Entity::find().count(&tx).await?, 0);
    let rows = (0..9).map(|index| device_row(index, 1_000)).collect();
    assert_eq!(small.insert(rows).await?, 9);
    let mut count = 0;
    let error = small.remove(&[], &[], &[1_000, 1_001, 9_000]).await;
    if let Err(NGError::StorageError(StorageError::UnexpectedMutationCount {
        expected,
        affected,
        ..
    })) = error
    {
        assert_eq!((expected, affected), (1, 0));
        count = Entity::find().count(&tx).await?;
    }
    assert_eq!(count, 7);
    tx.rollback().await?;
    assert_eq!(Entity::find().count(&db).await?, 0);
    Ok(())
}
/// The publisher owns a bounded source iterator. The first completed page
/// signals the control cohort without waiting for any observer inside SQL.
struct TopologyLoad {
    profile: Load,
    running: Sender<Instant>,
}

#[derive(Debug, Clone, Copy)]
enum Load {
    Seed,
    Grow,
    Rename,
    Remove,
    Repopulate,
}

#[async_trait]
impl WriteCommand for TopologyLoad {
    type Output = ();
    type Error = NGError;

    async fn execute(self, db: &DatabaseConnection, commit: WriteCommit) -> NGResult<()> {
        let tx = begin_writer(db).await?;
        let mut signal = Some(self.running);
        let result: NGResult<()> = async {
            let pages = match self.profile {
                Load::Seed => 0..1,
                Load::Grow => 1..100,
                _ => 0..100,
            };
            let batch = Batch::new(&tx, 4 * 1024 * 1024, 100_000).await?;
            for page in pages {
                let span = page * 1000..(page + 1) * 1000;
                match self.profile {
                    Load::Seed | Load::Grow | Load::Repopulate => {
                        batch.insert(span.map(numbered_point).collect()).await?;
                    }
                    Load::Rename => {
                        let changes = span
                            .map(|n| {
                                let row = numbered_point(n);
                                let mut complete = row;
                                complete.min_value = Set(None);
                                complete.max_value = Set(None);
                                complete.transform_data_type = Set(None);
                                complete.transform_scale = Set(None);
                                complete.transform_offset = Set(None);
                                let prior: PointModel =
                                    complete.try_into_model().map_err(StorageError::database)?;
                                let mut next = prior.clone();
                                next.name = format!("moved-{}", (n + 1) % 3);
                                Ok(next.edit(&prior))
                            })
                            .collect::<StorageResult<Vec<_>>>()?;
                        batch
                            .update("point", changes, Edit::<PointModel>::active)
                            .await?;
                    }
                    Load::Remove => {
                        let ids = span.map(|n| n + 100_000).collect::<Vec<_>>();
                        batch.remove(&ids, &[], &[]).await?;
                    }
                }
                if let Some(sender) = signal.take() {
                    sender
                        .send(Instant::now())
                        .map_err(|_| NGError::ServiceUnavailable)?;
                }
            }
            Ok(())
        }
        .await;
        commit.conclude(tx, result).await
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "explicit shared writer and 100k-point control completion profile"]
async fn admitted_control_results_survive_a_hundred_thousand_row_writer() -> TestResult {
    let fixture = registration_database::database().await?;
    let db = fixture.connection();
    let tx = db.begin().await?;
    let mut device = device_row(0, 1000);
    device.channel_id = Set(2);
    batch(&tx).await?.insert(vec![device]).await?;
    tx.commit().await?;
    let api = fixture.installed.control_operations();
    let writer = &fixture.installed.writer;
    let input = &fixture.receiving;
    let timeout = Duration::from_millis(ControlSettings::default().default_timeout_ms);
    let mut expected_total = 0_i64;
    for profile in [
        Load::Seed,
        Load::Grow,
        Load::Rename,
        Load::Remove,
        Load::Repopulate,
    ] {
        let mut ids = Vec::new();
        for n in 0..12 {
            let key = format!("cohort-{profile:?}-{n}");
            let mut request = registration_database::request(&key, &key);
            request.binding.requires_termination = false;
            let id = registration_database::operation(
                api.register(
                    control_registration(&request, input)?,
                    &registration_database::limits(),
                    input,
                )
                .await?,
            )
            .operation_id;
            api.record_dispatch(
                id,
                State::Registered,
                None,
                Phase::Operate,
                Dispatch::default(),
                input,
            )
            .await?;
            ids.push(id);
        }
        let (running, entered) = oneshot::channel();
        let admitted = WriteAdmission {
            class: WriteClass::Application,
            bytes: 4 * 1024 * 1024,
            work: 100_000,
            deadline: None,
        };
        let publishing = writer.submit(admitted, || Ok(TopologyLoad { profile, running }));
        let outcomes = async {
            let announced = entered.await?;
            let mut elapsed = Vec::new();
            let results = join_all(ids.iter().map(|id| async {
                let completed = api
                    .record_transition(
                        *id,
                        State::Dispatching,
                        Some(Phase::Operate),
                        registration_database::evidence(State::ProtocolSucceeded),
                        input,
                    )
                    .await?;
                assert_eq!(completed.operation_id, *id);
                assert_eq!(completed.state, State::ProtocolSucceeded);
                // The terminal protocol transition and its final driver report
                // occupy distinct audit slots. Both must be durably settled.
                let report = api
                    .prepare_completion(
                        *id,
                        json_copy::copy_value(
                            input,
                            &(serde_json::json!({
                                "outcome":"protocolSucceeded","acknowledged":true,
                            })),
                        )?,
                        input,
                    )?
                    .persist()
                    .await?;
                assert_eq!(report.state, State::ProtocolSucceeded);
                assert!(report.completion_fingerprint.is_some());
                Ok::<_, Box<dyn StdError>>(announced.elapsed())
            }))
            .await;
            for result in results {
                elapsed.push(result?);
            }
            elapsed.sort_unstable();
            Ok::<_, Box<dyn StdError>>(elapsed)
        };
        let (published, results) = tokio::join!(publishing, outcomes);
        published?;
        let elapsed = results?;
        expected_total += i64::try_from(ids.len())?;
        assert_eq!(elapsed.len(), ids.len());
        let p99 = elapsed[(elapsed.len() * 99).div_ceil(100) - 1];
        let max = *elapsed.last().ok_or("no completed operations")?;
        let expired = elapsed.iter().filter(|t| **t >= timeout).count();
        let confirmed = registration_database::number(&db,
            "SELECT COUNT(*) AS n FROM control_operation WHERE state='protocolSucceeded' AND completion_fingerprint IS NOT NULL AND remaining_bytes=0", "n").await?;
        assert_eq!(confirmed, expected_total);
        assert!(!registration_database::channel_occupied(&db, 1).await?);
        let expected_points = match profile {
            Load::Seed => 1000,
            Load::Remove => 0,
            _ => 100_000,
        };
        assert_eq!(PointEntity::find().count(&db).await?, expected_points);
        assert_eq!(
            expired, 0,
            "{profile:?} exceeded {timeout:?}, p99 {p99:?}, max {max:?}"
        );
    }
    fixture.close().await?;
    Ok(())
}

#[tokio::test]
async fn missing_feedback_is_recovered_online_without_releasing_physical_occupancy() -> TestResult {
    let fixture = registration_database::database().await?;
    let db = fixture.connection();
    let tx = db.begin().await?;
    let mut point = numbered_point(0);
    point.device_id = Set(7);
    batch(&tx).await?.insert(vec![point]).await?;
    tx.commit().await?;
    let api = fixture.installed.control_operations();
    let input = &fixture.receiving;
    let until = Utc::now().timestamp_millis() + 60_000;
    let baseline = |activation: u64| -> Result<Baseline, Box<dyn StdError>> {
        Ok(Baseline {
            point_id: 100_000.try_into()?,
            original: to_raw_value(
                &serde_json::json!({"activation":activation.to_string(),"point_key":7}),
            )?,
            deadline_ms: until,
        })
    };
    let mut cursor = PendingCursor::default();
    for (attempt, key) in ["orphan", "successor"].into_iter().enumerate() {
        let request = registration_database::request(key, key);
        let id = registration_database::operation(
            api.register(
                control_registration(&request, input)?,
                &registration_database::limits(),
                input,
            )
            .await?,
        )
        .operation_id;
        db.execute_raw(Statement::from_sql_and_values(
            DatabaseBackend::Sqlite,
            "INSERT INTO operation_feedback(operation_id,point_id,condition,verdict)
             VALUES(?,100000,'{}','waiting')",
            [id.to_string().into()],
        ))
        .await?;
        let check_protected = async || -> TestResult {
            let tx = db.begin().await?;
            let batch = batch(&tx).await?;
            assert!(matches!(
                batch.remove(&[100_000], &[], &[]).await,
                Err(NGError::ConfigurationConflict(_))
            ));
            assert!(matches!(
                batch.remove(&[], &[], &[7]).await,
                Err(NGError::ConfigurationConflict(_))
            ));
            assert!(matches!(
                batch.remove_channel_children(1).await,
                Err(NGError::ConfigurationConflict(_))
            ));
            tx.rollback().await?;
            Ok(())
        };
        check_protected().await?;
        let original = baseline(4)?;
        let mut owner = api.reserve_feedback(id, &original)?;
        assert!(api.reserve_feedback(id, &original).is_err());
        api.record_dispatch(
            id,
            State::Registered,
            None,
            Phase::Operate,
            Dispatch {
                authorization: None,
                baselines: vec![original],
            },
            input,
        )
        .await?;
        check_protected().await?;
        assert_eq!(api.recover_feedback_page(&mut cursor).await?, 0);
        if attempt == 0 {
            let mut stale = api.reserve_feedback(id, &baseline(3)?)?;
            drop(owner);
            assert_eq!(api.recover_feedback_page(&mut cursor).await?, 1);
            assert_eq!(api.recover_feedback_page(&mut cursor).await?, 0);
            assert!(stale.persist().await.is_err());
            assert!(registration_database::channel_occupied(&db, 1).await?);
        } else {
            owner.record(Verdict::Satisfied, to_raw_value(&"fresh")?)?;
            owner.persist().await?;
        }
    }
    for verdict in ["satisfied", "uncertain"] {
        let count = registration_database::number(&db, &format!(
            "SELECT count(*) AS n FROM operation_feedback WHERE point_id=100000 AND verdict='{verdict}'"),"n").await?;
        assert_eq!(count, 1);
    }
    assert!(registration_database::channel_occupied(&db, 1).await?);
    fixture.close().await?;
    Ok(())
}
