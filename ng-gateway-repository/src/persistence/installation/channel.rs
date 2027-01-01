use sea_orm::{ConnectionTrait, DatabaseBackend, DatabaseTransaction, DbErr, Statement};

pub(super) async fn create(db: &DatabaseTransaction) -> Result<(), DbErr> {
    db.execute_raw(Statement::from_string(DatabaseBackend::Sqlite, SCHEMA))
        .await?;
    Ok(())
}

const SCHEMA: &str = r#"CREATE TABLE channel_configuration (
                channel_id INTEGER PRIMARY KEY NOT NULL,
                desired_revision INTEGER NOT NULL DEFAULT 1,
                applied_revision INTEGER NULL,
                state TEXT NOT NULL DEFAULT 'pending',
                last_error TEXT NULL,
                updated_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
                CONSTRAINT channel_configuration_owner FOREIGN KEY (channel_id)
                    REFERENCES channel(id) ON DELETE CASCADE,
                CONSTRAINT channel_configuration_desired_positive
                    CHECK (typeof(desired_revision) = 'integer' AND desired_revision > 0),
                CONSTRAINT channel_configuration_applied_valid
                    CHECK (applied_revision IS NULL OR
                        (typeof(applied_revision) = 'integer' AND applied_revision > 0
                         AND applied_revision <= desired_revision)),
                CONSTRAINT channel_configuration_state_known
                    CHECK (state IN ('pending', 'activating', 'confirming', 'blocked', 'active', 'disabled', 'failed')),
                CONSTRAINT channel_configuration_applied_state
                    CHECK (state NOT IN ('active', 'disabled') OR
                        (applied_revision IS NOT NULL AND applied_revision = desired_revision)),
                CONSTRAINT channel_configuration_diagnostic_state
                    CHECK ((state IN ('failed', 'blocked') AND last_error IS NOT NULL
                            AND typeof(last_error) = 'text' AND length(trim(last_error)) > 0
                            AND length(CAST(last_error AS BLOB)) <= 4096)
                        OR (state NOT IN ('failed', 'blocked') AND last_error IS NULL)),
                CONSTRAINT channel_configuration_timestamp_valid
                    CHECK (typeof(updated_at) = 'text' AND julianday(updated_at) IS NOT NULL)
            )"#;
