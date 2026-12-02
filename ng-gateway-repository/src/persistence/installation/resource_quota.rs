//! Durable quota change intent and runtime acknowledgement in the boot schema.

use sea_orm::{ConnectionTrait, DatabaseBackend, DatabaseTransaction, DbErr, Statement};

/// Register the gateway and scoped app journals as part of the normal boot schema.
pub(super) async fn create(db: &DatabaseTransaction) -> Result<(), DbErr> {
    for sql in [
        "CREATE TABLE resource_quota_change (
            operation_id TEXT NOT NULL PRIMARY KEY CHECK(length(operation_id)=36),
            actor_id INTEGER NOT NULL CHECK(actor_id>0),
            request_id TEXT NOT NULL CHECK(length(request_id)=36),
            phase INTEGER NOT NULL CHECK(phase BETWEEN 1 AND 6),
            intent TEXT NOT NULL CHECK(length(intent) BETWEEN 1 AND 4096 AND json_valid(intent)),
            applied_owner TEXT CHECK(applied_owner IS NULL OR length(applied_owner)=36),
            applied_revision TEXT CHECK(applied_revision IS NULL OR length(applied_revision) BETWEEN 1 AND 20),
            created_at_ms INTEGER NOT NULL CHECK(created_at_ms>0),
            updated_at_ms INTEGER NOT NULL CHECK(updated_at_ms>=created_at_ms),
            CHECK((phase=3 AND applied_owner IS NOT NULL AND applied_revision IS NOT NULL)
                OR (phase<>3 AND applied_owner IS NULL AND applied_revision IS NULL)),
            UNIQUE(actor_id, request_id)
        )",
        "CREATE UNIQUE INDEX resource_quota_single_unresolved
            ON resource_quota_change((1)) WHERE phase IN (1, 2, 5)",
        "CREATE TABLE app_queue_quota_change (
            operation_id TEXT NOT NULL PRIMARY KEY CHECK(length(operation_id)=36),
            request_id TEXT NOT NULL CHECK(length(request_id)=36),
            actor_id INTEGER NOT NULL CHECK(actor_id>0),
            app_id INTEGER NOT NULL CHECK(app_id>0),
            desired_revision INTEGER NOT NULL CHECK(desired_revision>1),
            phase INTEGER NOT NULL CHECK(phase BETWEEN 1 AND 6),
            intent TEXT NOT NULL CHECK(length(intent) BETWEEN 1 AND 4096 AND json_valid(intent)),
            applied_owner TEXT CHECK(applied_owner IS NULL OR length(applied_owner)=36),
            created_at_ms INTEGER NOT NULL CHECK(created_at_ms>0),
            updated_at_ms INTEGER NOT NULL CHECK(updated_at_ms>=created_at_ms),
            CHECK((phase=2 AND applied_owner IS NOT NULL) OR (phase<>2 AND applied_owner IS NULL)),
            UNIQUE(app_id, actor_id, request_id),
            UNIQUE(app_id, desired_revision)
        )",
        "CREATE TABLE quota_alarm_rule (
            id INTEGER NOT NULL PRIMARY KEY AUTOINCREMENT CHECK(id BETWEEN 1 AND 2147483647),
            resource TEXT NOT NULL,
            app_id INTEGER NOT NULL DEFAULT 0 CHECK(app_id BETWEEN 0 AND 2147483647),
            revision INTEGER NOT NULL CHECK(revision>0),
            metric INTEGER NOT NULL,
            severity INTEGER NOT NULL CHECK(severity IN (1,2)),
            enabled INTEGER NOT NULL CHECK(enabled IN (0,1)),
            high_threshold INTEGER NOT NULL CHECK(high_threshold BETWEEN 2 AND
                CASE metric WHEN 3 THEN 100000 WHEN 4 THEN 300000 WHEN 5 THEN 2 WHEN 6 THEN 2 WHEN 7 THEN 2
                    WHEN 8 THEN 100000 WHEN 10 THEN 100000 WHEN 12 THEN 2 WHEN 13 THEN 300000 ELSE 1000 END),
            clear_threshold INTEGER NOT NULL CHECK(clear_threshold BETWEEN 1 AND high_threshold-1),
            fire_after_ms INTEGER NOT NULL CHECK(fire_after_ms BETWEEN 1000 AND 3600000),
            recover_after_ms INTEGER NOT NULL CHECK(recover_after_ms BETWEEN 1000 AND 3600000),
            CHECK((resource='extension_store' AND app_id=0 AND id BETWEEN 1 AND 9 AND metric BETWEEN 1 AND 7)
               OR (resource='quota_management' AND app_id=0 AND id=10 AND metric=8 AND severity=1)
               OR (resource='northward_app_queue' AND app_id>0 AND id>10 AND metric BETWEEN 9 AND 13 AND severity=1)),
            UNIQUE(resource,app_id,metric,severity)
        )",
        "CREATE INDEX quota_alarm_rule_scope ON quota_alarm_rule(app_id,id)",
        "INSERT INTO quota_alarm_rule
            (id, resource, revision, metric, severity, enabled, high_threshold, clear_threshold, fire_after_ms, recover_after_ms)
         VALUES
            (1,'extension_store',1,1,1,1,800,700,30000,60000),
            (2,'extension_store',1,1,2,1,950,850,30000,60000),
            (3,'extension_store',1,2,1,1,800,700,30000,60000),
            (4,'extension_store',1,2,2,1,950,850,30000,60000),
            (5,'extension_store',1,3,1,1,5,1,30000,60000),
            (6,'extension_store',1,4,1,1,2000,1000,5000,10000),
            (7,'extension_store',1,5,1,1,2,1,30000,60000),
            (8,'extension_store',1,6,2,1,2,1,30000,60000),
            (9,'extension_store',1,7,1,1,2,1,30000,60000),
            (10,'quota_management',1,8,1,1,5,1,30000,60000)",
        "CREATE TRIGGER quota_alarm_seed_app_rules AFTER INSERT ON app
         BEGIN
            INSERT INTO quota_alarm_rule
                (resource,app_id,revision,metric,severity,enabled,high_threshold,clear_threshold,fire_after_ms,recover_after_ms)
            VALUES
                ('northward_app_queue',NEW.id,1,9,1,1,950,850,30000,60000),
                ('northward_app_queue',NEW.id,1,10,1,1,5,1,30000,60000),
                ('northward_app_queue',NEW.id,1,11,1,1,950,800,30000,60000),
                ('northward_app_queue',NEW.id,1,12,1,1,2,1,30000,60000),
                ('northward_app_queue',NEW.id,1,13,1,1,30000,10000,5000,10000);
         END",
        "CREATE TABLE quota_alarm_rule_event (
             sequence INTEGER PRIMARY KEY,
             rule_id INTEGER NOT NULL REFERENCES quota_alarm_rule(id),
             recorded_at_ms INTEGER NOT NULL CHECK(recorded_at_ms>0),
             event TEXT NOT NULL CHECK(length(event) BETWEEN 2 AND 4096 AND json_valid(event))
        )",
        "CREATE INDEX quota_alarm_rule_event_parent
            ON quota_alarm_rule_event(rule_id,sequence)",
        "CREATE TABLE quota_alarm (
            id TEXT NOT NULL PRIMARY KEY CHECK(length(id)=36),
            rule_id INTEGER NOT NULL REFERENCES quota_alarm_rule(id),
            active INTEGER NOT NULL CHECK(active IN (0,1)),
            revision INTEGER NOT NULL CHECK(revision>0),
            opened_at_ms INTEGER NOT NULL CHECK(opened_at_ms>0),
            record TEXT NOT NULL CHECK(length(record) BETWEEN 2 AND 4096 AND json_valid(record)),
            CHECK(json_extract(record,'$.id')=id AND json_extract(record,'$.ruleId')=rule_id)
        )",
        "CREATE UNIQUE INDEX quota_alarm_single_active ON quota_alarm(rule_id) WHERE active=1",
        "CREATE INDEX quota_alarm_listing ON quota_alarm(active DESC, opened_at_ms DESC, id)",
        "CREATE INDEX quota_alarm_rule_history ON quota_alarm(rule_id)",
        "CREATE TABLE quota_alarm_event (
             sequence INTEGER PRIMARY KEY,
             alarm_id TEXT NOT NULL REFERENCES quota_alarm(id),
             recorded_at_ms INTEGER NOT NULL CHECK(recorded_at_ms>0),
             event TEXT NOT NULL CHECK(length(event) BETWEEN 2 AND 4096 AND json_valid(event))
        )",
        "CREATE INDEX quota_alarm_event_parent ON quota_alarm_event(alarm_id,sequence)",
        "CREATE TABLE quota_alarm_app_sample (
            app_id INTEGER NOT NULL PRIMARY KEY REFERENCES app(id) ON DELETE CASCADE,
            monitor_id TEXT NOT NULL CHECK(length(monitor_id)=36),
            monitor_elapsed_ms INTEGER NOT NULL CHECK(monitor_elapsed_ms>=0),
            sampled_at_ms INTEGER NOT NULL CHECK(sampled_at_ms>0),
            history_saturated INTEGER NOT NULL CHECK(history_saturated IN (0,1)),
            owner_id TEXT CHECK(owner_id IS NULL OR length(owner_id)=36),
            policy_revision INTEGER CHECK(policy_revision>0),
            owner_uptime_ms INTEGER CHECK(owner_uptime_ms>=0),
            refusals_total TEXT CHECK(length(refusals_total) BETWEEN 1 AND 20),
            progress_handoffs TEXT CHECK(length(progress_handoffs) BETWEEN 1 AND 20),
            CHECK((owner_id IS NULL AND policy_revision IS NULL AND owner_uptime_ms IS NULL AND refusals_total IS NULL AND progress_handoffs IS NULL)
               OR (owner_id IS NOT NULL AND policy_revision IS NOT NULL AND owner_uptime_ms IS NOT NULL AND refusals_total IS NOT NULL))
        )",
        "CREATE INDEX quota_alarm_fresh_apps ON quota_alarm_app_sample(monitor_id,monitor_elapsed_ms)
            WHERE owner_id IS NOT NULL",
        "CREATE TABLE quota_alarm_app_history_budget (
            id INTEGER NOT NULL PRIMARY KEY CHECK(id=1),
            alarms INTEGER NOT NULL CHECK(alarms BETWEEN 0 AND 32768),
            rule_edits INTEGER NOT NULL CHECK(rule_edits BETWEEN 0 AND 32768)
        )",
        "INSERT INTO quota_alarm_app_history_budget VALUES (1,0,0)",
        "CREATE TRIGGER quota_alarm_charge_app_history AFTER INSERT ON quota_alarm
            WHEN (SELECT app_id FROM quota_alarm_rule WHERE id=NEW.rule_id)>0
            BEGIN UPDATE quota_alarm_app_history_budget SET alarms=alarms+1 WHERE id=1; END",
        "CREATE TRIGGER quota_alarm_charge_app_rule_history AFTER INSERT ON quota_alarm_rule_event
            WHEN (SELECT app_id FROM quota_alarm_rule WHERE id=NEW.rule_id)>0
            BEGIN UPDATE quota_alarm_app_history_budget SET rule_edits=rule_edits+1 WHERE id=1; END",
    ] {
        db.execute_raw(Statement::from_string(DatabaseBackend::Sqlite, sql))
            .await?;
    }
    Ok(())
}
