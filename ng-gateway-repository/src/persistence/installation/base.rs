use super::catalog::{InitContext, NGInitializer};
use sea_orm::{ConnectionTrait, DatabaseBackend, DatabaseTransaction, DbErr, Statement};
use tracing::{info, instrument};

pub(super) async fn create_tables(
    db: &DatabaseTransaction,
    catalog: &[&dyn NGInitializer],
) -> Result<(), DbErr> {
    let backend = DatabaseBackend::Sqlite;
    for initializer in catalog {
        db.execute(&initializer.to_create_table_stmt(backend))
            .await?;
    }
    Ok(())
}

pub(super) async fn create_indexes(
    db: &DatabaseTransaction,
    catalog: &[&dyn NGInitializer],
) -> Result<(), DbErr> {
    let backend = DatabaseBackend::Sqlite;
    for initializer in catalog {
        for stmt in initializer
            .to_create_indexes_stmt(backend)
            .unwrap_or_default()
        {
            db.execute(&stmt).await?;
        }
    }
    Ok(())
}

/// Create SQLite triggers to automatically update the `updated_at` column on row updates.
///
/// For SQLite, column defaults do not support `ON UPDATE CURRENT_TIMESTAMP`. We therefore
/// create an `AFTER UPDATE` trigger per table that contains an `UpdatedAt` column. The
/// trigger updates the `updated_at` field only when the application has not explicitly
/// changed it, and it uses a `WHEN` clause to prevent infinite recursion.
pub(super) async fn create_updated_at_triggers(
    db: &DatabaseTransaction,
    catalog: &[&dyn NGInitializer],
) -> Result<(), DbErr> {
    for initializer in catalog {
        if !initializer.has_update_col() {
            continue;
        }

        let table_name = initializer.name();
        let trigger_name = format!("trg_{}_updated_at", table_name);
        let sql = format!(
            r#"
            CREATE TRIGGER "{trigger_name}"
            AFTER UPDATE ON "{table_name}"
            FOR EACH ROW
            WHEN NEW."updated_at" = OLD."updated_at"
            BEGIN
                UPDATE "{table_name}" SET "updated_at" = CURRENT_TIMESTAMP WHERE rowid = NEW.rowid;
            END;
            "#
        );

        db.execute_raw(Statement::from_string(DatabaseBackend::Sqlite, sql))
            .await?;
    }

    Ok(())
}

#[instrument(name = "seeding-data", skip_all)]
pub(super) async fn seed_data(
    db: &DatabaseTransaction,
    catalog: &[&dyn NGInitializer],
) -> Result<(), DbErr> {
    let mut ctx = InitContext::default();
    for initializer in catalog {
        info!(initializer = initializer.name(), "start seeding data",);
        initializer.seeding_data(db, &mut ctx).await?;
        info!(initializer = initializer.name(), "seeding data success",);
    }
    Ok(())
}
