//! Actual SQLite bulk mutations use explicit transactions and exact declared footprints.

use crate::{
    action::ActionRepository,
    channel_configuration::identifiers::TopologyIds,
    configuration_change::ConfigurationMutation,
    device::DeviceRepository,
    persistence::{
        action::{
            self, ActiveModel as ActionActiveModel, Column as ActionColumn, Entity as ActionEntity,
        },
        channel::Entity as ChannelEntity,
        device::{ActiveModel, Column, Entity},
        integer_enum::{AccessMode, DataPointType, DataType, Status},
        point::{ActiveModel as PointActiveModel, Entity as PointEntity},
    },
    point::PointRepository,
};
use ng_gateway_domain::{
    domain::{
        action::{self as domain_action, NewAction, UpdateAction},
        configuration::ConfigurationChange,
    },
    error::{storage::StorageError, StorageResult},
};
use ng_gateway_sdk::sdk;
use ng_gateway_test_support::sqlite::{database_cause, InstalledSqlite};
use sea_orm::{
    ActiveValue::Set, ColumnTrait, ConnectOptions, ConnectionTrait, Database, DatabaseBackend,
    DatabaseConnection, DatabaseTransaction, DbErr, EntityTrait, PaginatorTrait, QueryFilter,
    QueryOrder, QuerySelect, RuntimeErr, Statement, TransactionTrait,
};
use serde_json::Value;
use std::error::Error as StdError;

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
        DeviceRepository::create_many(Vec::new(), &transaction).await?,
        0
    );
    assert_eq!(
        PointRepository::create_many(Vec::new(), &transaction).await?,
        0
    );
    assert_eq!(
        ActionRepository::create_many(Vec::new(), &transaction).await?,
        0
    );
    let devices = (0..201).map(|index| device_row(index, 1_000)).collect();
    assert_eq!(
        DeviceRepository::create_many(devices, &transaction).await?,
        201
    );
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
    assert_eq!(
        PointRepository::create_many(points, &transaction).await?,
        201
    );
    let actions = (0..201)
        .map(|index| ActionActiveModel {
            target: Set(action::Target(
                ng_gateway_models::control::method::ActionTarget::Parameters,
            )),
            id: Set(3_000 + index),
            device_id: Set(1_000 + index),
            name: Set(format!("action-{index}")),
            command: Set(format!("set-{index}")),
            inputs: Set(action::Parameters(Vec::new())),
        })
        .collect();
    assert_eq!(
        ActionRepository::create_many(actions, &transaction).await?,
        201
    );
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
    let error = DeviceRepository::create_many(rows, &transaction)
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
        DeviceRepository::create_many(vec![device_row(0, 1_000)], &transaction).await?,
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
        target: ng_gateway_models::control::method::ActionTarget::Parameters,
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
        uses_returning: bool,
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
            uses_returning: true,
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
            uses_returning: true,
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
            uses_returning: false,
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
        assert_eq!(
            DeviceRepository::create_many(vec![target, outside], &setup).await?,
            2
        );
        let mut actions: Vec<_> = (3000..3000 + case.count)
            .map(|id| ActionActiveModel {
                target: Set(action::Target(
                    ng_gateway_models::control::method::ActionTarget::Parameters,
                )),
                id: Set(id),
                device_id: Set(1000),
                name: Set(format!("action-{id}")),
                command: Set(format!("command-{id}")),
                inputs: Set(action::Parameters(Vec::new())),
            })
            .collect();
        actions.push(ActionActiveModel {
            target: Set(action::Target(
                ng_gateway_models::control::method::ActionTarget::Parameters,
            )),
            id: Set(2999),
            device_id: Set(1001),
            name: Set("outside".into()),
            command: Set("outside".into()),
            inputs: Set(action::Parameters(Vec::new())),
        });
        let expected = u64::try_from(actions.len())?;
        assert_eq!(
            ActionRepository::create_many(actions, &setup).await?,
            expected
        );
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
        let cause = match (case.uses_returning, database_cause(&error)) {
            (true, Some(DbErr::Query(RuntimeErr::SqlxError(cause))))
            | (false, Some(DbErr::Exec(RuntimeErr::SqlxError(cause)))) => cause,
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

async fn stage(
    change: ConfigurationChange,
    db: &DatabaseTransaction,
) -> StorageResult<ConfigurationMutation> {
    let ids = TopologyIds::projected(db, &change)
        .await
        .map_err(StorageError::database)?;
    ConfigurationMutation::stage(change, db, ids).await
}
