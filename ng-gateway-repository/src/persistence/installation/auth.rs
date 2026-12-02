use sea_orm::{ConnectionTrait, DatabaseBackend, DatabaseTransaction, DbErr, Statement};

pub(super) async fn create(db: &DatabaseTransaction) -> Result<(), DbErr> {
    for sql in STATEMENTS {
        db.execute_raw(Statement::from_string(DatabaseBackend::Sqlite, *sql))
            .await?;
    }
    for table in ["role", "relation", "casbin"] {
        for event in ["INSERT", "UPDATE", "DELETE"] {
            let name = format!("auth_policy_{table}_{}", event.to_ascii_lowercase());
            let sql = format!("CREATE TRIGGER {name} AFTER {event} ON {table} BEGIN UPDATE auth_policy_state SET revision=revision+1 WHERE id=1; END");
            db.execute_raw(Statement::from_string(DatabaseBackend::Sqlite, sql))
                .await?;
        }
    }
    Ok(())
}

const STATEMENTS: &[&str] = &[
            "CREATE UNIQUE INDEX user_username_auth_unique ON user(username)",
            "CREATE UNIQUE INDEX role_code_auth_unique ON role(code)",
            "CREATE TABLE auth_policy_state (id INTEGER PRIMARY KEY CHECK(id=1), revision INTEGER NOT NULL CHECK(typeof(revision)='integer' AND revision>0))",
            "INSERT INTO auth_policy_state(id,revision) VALUES(1,1)",
            "CREATE TABLE auth_identity (id INTEGER PRIMARY KEY CHECK(id=1), signing_key_digest TEXT NOT NULL CHECK(length(signing_key_digest)=64))",
            "CREATE TABLE auth_user_state (user_id INTEGER PRIMARY KEY REFERENCES user(id) ON DELETE CASCADE, generation INTEGER NOT NULL DEFAULT 1 CHECK(typeof(generation)='integer' AND generation>0), bootstrap_required INTEGER NOT NULL DEFAULT 1 CHECK(bootstrap_required IN (0,1)))",
            "INSERT INTO auth_user_state(user_id) SELECT id FROM user",
            "CREATE TABLE auth_session (session_id TEXT PRIMARY KEY CHECK(length(session_id)=36), request_id TEXT NOT NULL CHECK(length(request_id)=36), user_id INTEGER NOT NULL REFERENCES user(id) ON DELETE CASCADE, credential_generation INTEGER NOT NULL CHECK(typeof(credential_generation)='integer' AND credential_generation>0), created_at INTEGER NOT NULL, expires_at INTEGER NOT NULL CHECK(typeof(expires_at)='integer' AND expires_at>created_at), revoked_at INTEGER NULL, UNIQUE(user_id,request_id))",
            "CREATE INDEX auth_session_user_expiry ON auth_session(user_id,expires_at)",
            "CREATE INDEX auth_session_expiry ON auth_session(expires_at)",
            "CREATE TRIGGER auth_user_insert AFTER INSERT ON user BEGIN INSERT INTO auth_user_state(user_id) VALUES(NEW.id); UPDATE auth_policy_state SET revision=revision+1 WHERE id=1; END",
            "CREATE TRIGGER auth_user_credentials AFTER UPDATE OF password,status ON user WHEN NEW.password IS NOT OLD.password OR NEW.status IS NOT OLD.status BEGIN UPDATE auth_user_state SET generation=generation+1 WHERE user_id=NEW.id; UPDATE auth_session SET revoked_at=unixepoch() WHERE user_id=NEW.id AND revoked_at IS NULL; UPDATE auth_policy_state SET revision=revision+1 WHERE id=1; END",
            "CREATE TRIGGER auth_user_delete AFTER DELETE ON user BEGIN UPDATE auth_policy_state SET revision=revision+1 WHERE id=1; END",
        ];
