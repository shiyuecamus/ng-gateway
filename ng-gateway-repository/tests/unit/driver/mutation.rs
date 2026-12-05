//! Only ordinary Driver table model writes; no guard, installation, authority or control runs.
use super::*;
use ::chrono::DateTime;
use ng_gateway_runtime::{
    admission::{native::NativeJoinScope, ByteBudget},
    allocation::Buffer,
};
use sea_orm::{
    sqlx::{
        self,
        sqlite::{SqliteConnectOptions, SqlitePoolOptions},
        ConnectOptions,
    },
    ActiveModelTrait, DatabaseConnection, SqlxSqliteConnector, TransactionTrait,
};
use std::{error::Error, io::Result as StdResult, mem::discriminant};
use tokio::runtime::Handle;

/// Exercise the same single-connection transaction boundary as installed registration.
async fn insert(
    driver: ActiveModel,
    db: &DatabaseConnection,
    receiving: &Shared<DataLease>,
) -> Result<BackingOwner<Model, ByteLease>, DriverMutationError> {
    let tx = db.begin().await?;
    match create(driver, &tx, receiving).await {
        Ok(row) => {
            tx.commit().await?;
            Ok(row)
        }
        Err(cause) => {
            tx.rollback().await?;
            Err(cause)
        }
    }
}

/// Every setup failure preserves its native source.
type TestResult<T = ()> = Result<T, Box<dyn Error + Send + Sync>>;
/// Independent real pools keep ORM baseline and received writes on separate native rows.
struct Fixture {
    db: DatabaseConnection,
    rows: ByteBudget,
    native: NativeJoinScope,
}
impl Fixture {
    /// Create only a standalone table with original Driver column types.
    async fn new(large_default: bool) -> TestResult<Self> {
        let budget = ByteBudget::try_new(16 * 1024 * 1024)?;
        let native = NativeJoinScope::new(&Handle::current(), &budget, 2)?;
        let rows = ByteBudget::try_new(16 * 1024 * 1024)?;
        let options = "sqlite::memory:"
            .parse::<SqliteConnectOptions>()?
            .admitted_on(&native)
            .row_data_budget(&rows)
            .max_value_bytes(4 * 1024 * 1024)
            .max_result_rows(128)
            .max_result_bytes(8 * 1024 * 1024)
            .disable_statement_logging();
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(options)
            .await?;
        let description = if large_default {
            "DEFAULT (hex(zeroblob(65536)))"
        } else {
            "DEFAULT NULL"
        };
        sqlx::query(sqlx::AssertSqlSafe(format!("CREATE TABLE driver(id INTEGER PRIMARY KEY AUTOINCREMENT,name TEXT NOT NULL DEFAULT 'fixture',description TEXT {description},driver_type TEXT NOT NULL DEFAULT 'fixture',source INTEGER NOT NULL DEFAULT 0,version TEXT NOT NULL DEFAULT '1.0.0',boot_contract TEXT NOT NULL DEFAULT 'boot',sdk_version TEXT NOT NULL DEFAULT 'sdk',os_type INTEGER NOT NULL DEFAULT 2,os_arch INTEGER NOT NULL DEFAULT 1,size INTEGER NOT NULL DEFAULT 1,path TEXT NOT NULL DEFAULT '/fixture',checksum TEXT NOT NULL DEFAULT 'digest',metadata TEXT NOT NULL DEFAULT '{{}}',created_at TEXT,updated_at TEXT)"))).execute(&pool).await?;
        Ok(Self {
            db: SqlxSqliteConnector::from_sqlx_sqlite_pool(pool),
            rows,
            native,
        })
    }
    /// Close the actual pool and join its native owner before checking released row data.
    async fn close(self) -> TestResult {
        let closed = self.db.close().await;
        let joined = self.native.shutdown().await;
        closed?;
        joined?;
        assert_eq!(self.rows.used_bytes(), ByteBudget::control_bytes()?);
        Ok(())
    }
}
/// Return one actual receiving capability without a second or reconstructed budget.
fn receiving(original: &ByteBudget) -> StdResult<Shared<DataLease>> {
    Shared::try_new(original, || {
        DataLease::from(ByteLease::new(original.clone()))
    })
}
/// Select the real changed columns while keeping unset and unchanged values distinct.
fn change(case: usize) -> ActiveModel {
    let mut value = ActiveModel {
        id: ActiveValue::Set(1),
        ..Default::default()
    };
    match case {
        0 => {}
        1 => {
            value.name = ActiveValue::Set("changed".into());
            value.description = ActiveValue::Set(None);
        }
        2 => {
            value.metadata = ActiveValue::Set(
                serde_json::json!({"data":[null,true,"界",18446744073709551615_u64]}),
            )
        }
        3 => {
            value.updated_at = ActiveValue::Set(Some(
                DateTime::from_timestamp(1793600000, 123456789).expect("fixed calendar"),
            ))
        }
        _ => {
            value.name = ActiveValue::Unchanged("ignored".into());
            value.metadata = ActiveValue::Unchanged(serde_json::json!({"ignored":true}));
        }
    }
    value
}

/// Compare the actual original ActiveModel update, including its noop branch and every returned field.
#[tokio::test]
async fn original_update_noop_metadata_dates_and_returning_models_match() -> TestResult {
    for case in 0..5 {
        let baseline = Fixture::new(false).await?;
        let actual = Fixture::new(false).await?;
        ActiveModel {
            id: ActiveValue::Set(1),
            ..Default::default()
        }
        .insert(&baseline.db)
        .await?;
        ActiveModel {
            id: ActiveValue::Set(1),
            ..Default::default()
        }
        .insert(&actual.db)
        .await?;
        let original = ByteBudget::try_new(4 * 1024 * 1024)?;
        let receipt = receiving(&original)?;
        let transaction = actual.db.begin().await?;
        let expected = change(case).update(&baseline.db).await?;
        let value = update(change(case), &transaction, &receipt).await?;
        assert_eq!(&*value, &expected);
        drop(value);
        transaction.commit().await?;
        baseline.close().await?;
        actual.close().await?;
    }
    Ok(())
}

/// Missing rows retain the original distinct noop versus changed-update error family and text.
#[tokio::test]
async fn original_update_missing_row_errors_match_without_projection_shortcuts() -> TestResult {
    for changed in [false, true] {
        let fixture = Fixture::new(false).await?;
        let original = ByteBudget::try_new(4 * 1024 * 1024)?;
        let receipt = receiving(&original)?;
        let mut value = ActiveModel {
            id: ActiveValue::Set(9),
            ..Default::default()
        };
        if changed {
            value.name = ActiveValue::Set("new".into());
        }
        let expected = value
            .clone()
            .update(&fixture.db)
            .await
            .err()
            .ok_or("missing update passed")?;
        let transaction = fixture.db.begin().await?;
        let actual = update(value, &transaction, &receipt)
            .await
            .err()
            .ok_or("received missing update passed")?;
        match actual {
            DriverMutationError::Database(actual) => {
                assert_eq!(discriminant(&actual), discriminant(&expected));
                assert_eq!(actual.to_string(), expected.to_string());
            }
            other => return Err(format!("error category changed: {other}").into()),
        }
        transaction.rollback().await?;
        fixture.close().await?;
    }
    Ok(())
}

/// Pooled native insert keeps the original defaults, full model and auto-generated primary key.
#[tokio::test]
async fn original_create_defaults_json_and_full_returned_model_match() -> TestResult {
    let baseline = Fixture::new(false).await?;
    let actual = Fixture::new(false).await?;
    let original = ByteBudget::try_new(4 * 1024 * 1024)?;
    let receipt = receiving(&original)?;
    for case in 0..3 {
        let value = if case == 0 {
            <ActiveModel as Default>::default()
        } else {
            ActiveModel {
                name: ActiveValue::Set("inserted".into()),
                metadata: ActiveValue::Set(serde_json::json!({"unicode":"界","nested":[1,null]})),
                ..Default::default()
            }
        };
        let expected = value.clone().insert(&baseline.db).await?;
        let received = insert(value, &actual.db, &receipt).await?;
        assert_eq!(&*received, &expected);
    }
    baseline.close().await?;
    actual.close().await?;
    Ok(())
}

/// Receiving the complete model is part of the same registration transaction.
#[tokio::test]
async fn create_result_refusal_rolls_back_without_publishing_a_row() -> TestResult {
    let fixture = Fixture::new(true).await?;
    let original = ByteBudget::try_new(48 * 1024)?;
    let receipt = receiving(&original)?;
    let result = insert(<ActiveModel as Default>::default(), &fixture.db, &receipt).await;
    assert!(matches!(
        result,
        Err(DriverMutationError::Control(
            ControlError::ReceivingCapacity
        ))
    ));
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM driver")
        .fetch_one(fixture.db.get_sqlite_connection_pool())
        .await?;
    assert_eq!(count, 0);
    fixture.close().await?;
    Ok(())
}

/// Quota refusal before SQL construction has no write effect and actual released credit recovers.
#[tokio::test]
async fn driver_statement_refusal_recovers_and_complete_result_outlives_pool() -> TestResult {
    let fixture = Fixture::new(false).await?;
    let original = ByteBudget::try_new(4 * 1024 * 1024)?;
    let baseline = original.used_bytes();
    let receipt = receiving(&original)?;
    let occupied = Buffer::try_new(&original, original.limit() - original.used_bytes(), |_| {
        0_u8
    })?;
    assert!(matches!(
        insert(<ActiveModel as Default>::default(), &fixture.db, &receipt).await,
        Err(DriverMutationError::Control(
            ControlError::ReceivingCapacity
        ))
    ));
    drop(occupied);
    let value = insert(<ActiveModel as Default>::default(), &fixture.db, &receipt).await?;
    assert_eq!(value.id, 1);
    drop(receipt);
    fixture.close().await?;
    let value = Shared::try_new(&original, || value)?;
    let alias = value.clone();
    drop(value);
    assert_eq!(alias.name, "fixture");
    assert!(original.used_bytes() > baseline);
    drop(alias);
    assert_eq!(original.used_bytes(), baseline);
    Ok(())
}
