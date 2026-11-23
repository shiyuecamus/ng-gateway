use ng_gateway_sdk::control_operation::ControlOperationState;
use sea_orm::{ConnectionTrait, DatabaseBackend, DatabaseTransaction, DbErr, Statement};

pub(super) async fn create(db: &DatabaseTransaction) -> Result<(), DbErr> {
    db.execute_raw(Statement::from_string(DatabaseBackend::Sqlite, SCHEMA))
        .await?;
    // SQLite matches partial indexes against the fixed predicate in the control list.
    for index in UNRESOLVED_INDEXES {
        let sql = format!(
            "{index} WHERE state NOT IN ({})",
            ControlOperationState::TERMINAL_SQL_VALUES
        );
        db.execute_raw(Statement::from_string(DatabaseBackend::Sqlite, sql))
            .await?;
    }
    for sql in STATEMENTS {
        db.execute_raw(Statement::from_string(DatabaseBackend::Sqlite, *sql))
            .await?;
    }
    Ok(())
}

const SCHEMA: &str = "CREATE TABLE control_operation_discovery (record_sequence INTEGER PRIMARY KEY CHECK(record_sequence>0), operation_id TEXT NOT NULL UNIQUE REFERENCES control_operation(operation_id) ON DELETE RESTRICT, principal TEXT NOT NULL, state TEXT NOT NULL, channel_id INTEGER NOT NULL, device_id INTEGER NOT NULL, authority_id TEXT NOT NULL, created_at_key TEXT NOT NULL CHECK(length(created_at_key)=28))";
const UNRESOLVED_INDEXES: &[&str] = &[
    "CREATE INDEX control_discovery_unresolved ON control_operation_discovery(record_sequence DESC)",
    "CREATE INDEX control_discovery_owner_unresolved ON control_operation_discovery(principal,record_sequence DESC)",
];

const STATEMENTS: &[&str] = &[
            "CREATE INDEX control_discovery_owner ON control_operation_discovery(principal,record_sequence DESC)",


            "CREATE INDEX control_discovery_state ON control_operation_discovery(state,record_sequence DESC)",
            "CREATE INDEX control_discovery_channel ON control_operation_discovery(channel_id,record_sequence DESC)",
            "CREATE INDEX control_discovery_device ON control_operation_discovery(device_id,record_sequence DESC)",
            "CREATE INDEX control_discovery_authority ON control_operation_discovery(authority_id,record_sequence DESC)",
            "CREATE INDEX control_discovery_time ON control_operation_discovery(created_at_key,record_sequence DESC)",
            "CREATE TRIGGER control_discovery_guard_insert BEFORE INSERT ON control_operation_discovery BEGIN SELECT CASE WHEN NOT EXISTS(SELECT 1 FROM control_operation o WHERE o.operation_id=NEW.operation_id AND o.principal=NEW.principal AND o.state=NEW.state AND o.channel_id=NEW.channel_id AND o.device_id=NEW.device_id AND o.authority_id=NEW.authority_id AND o.created_at_key=NEW.created_at_key) THEN RAISE(ABORT,'control discovery identity differs from audit') END; END",
            "CREATE TRIGGER control_discovery_guard_update BEFORE UPDATE ON control_operation_discovery BEGIN SELECT CASE WHEN NEW.record_sequence IS NOT OLD.record_sequence OR NEW.operation_id IS NOT OLD.operation_id OR NEW.principal IS NOT OLD.principal OR NEW.channel_id IS NOT OLD.channel_id OR NEW.device_id IS NOT OLD.device_id OR NEW.authority_id IS NOT OLD.authority_id OR NEW.created_at_key IS NOT OLD.created_at_key OR NEW.state IS NOT (SELECT o.state FROM control_operation o WHERE o.operation_id=OLD.operation_id) THEN RAISE(ABORT,'control discovery may only follow an audited state') END; END",
            "CREATE TRIGGER control_discovery_no_delete BEFORE DELETE ON control_operation_discovery BEGIN SELECT RAISE(ABORT,'control discovery sequence is permanent'); END",
            "CREATE TRIGGER control_discovery_utc_insert AFTER INSERT ON control_operation WHEN NEW.created_at NOT LIKE '%+00:00' OR NEW.created_at_key IS NULL OR length(NEW.created_at_key)!=28 BEGIN SELECT RAISE(ABORT,'control creation timestamp must be canonical UTC'); END",
            "CREATE TRIGGER control_discovery_insert AFTER INSERT ON control_operation BEGIN INSERT INTO control_operation_discovery(operation_id,principal,state,channel_id,device_id,authority_id,created_at_key) VALUES(NEW.operation_id,NEW.principal,NEW.state,NEW.channel_id,NEW.device_id,NEW.authority_id,NEW.created_at_key); END",
            "CREATE TRIGGER control_discovery_state AFTER UPDATE OF state ON control_operation WHEN NEW.state IS NOT OLD.state BEGIN UPDATE control_operation_discovery SET state=NEW.state WHERE operation_id=NEW.operation_id; END",
        ];
