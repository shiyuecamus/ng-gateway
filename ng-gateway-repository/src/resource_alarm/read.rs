//! Durable quota alarm catalogue reads over the installed SQLite pool.

use super::{
    decode_rule, invalid_record, nonnegative, positive, signed, statement, SqliteQuotaAlarms,
    StoredAlarm, APP_RULE_COUNT, EXTENSION_RULE_COUNT, MANAGEMENT_RULE_COUNT, RECORD_COLUMNS,
    RULE_COLUMNS,
};
use crate::persistence::app::Entity as App;
use async_trait::async_trait;
use chrono::DateTime;
use ng_gateway_domain::{
    domain::{
        resource_alarm::{
            AppAlarmClock, ArchivedAppAlarmPage, ArchivedAppAlarmScope, QuotaAlarm,
            QuotaAlarmEvent, QuotaAlarmHealth, QuotaAlarmRule, QuotaAlarmScope,
        },
        resource_quota::QuotaAmount,
    },
    error::{storage::StorageError, NGResult, StorageResult},
    ports::quota_alarm::QuotaAlarmReader,
};
use sea_orm::{ConnectionTrait, EntityTrait, PaginatorTrait, QueryResult};
use uuid::Uuid;

const ARCHIVE_PAGE_SIZE: usize = 20;

#[async_trait]
impl QuotaAlarmReader for SqliteQuotaAlarms {
    /// Get a bounded list with active alarms first and then the most recent history.
    async fn latest(&self, scope: QuotaAlarmScope) -> NGResult<Vec<QuotaAlarm>> {
        if let Some(app_id) = scope.app_id() {
            if self
                .db
                .query_one_raw(statement(
                    "SELECT id FROM quota_alarm_rule WHERE app_id=? LIMIT 1",
                    [app_id.into()],
                ))
                .await
                .map_err(StorageError::database)?
                .is_none()
            {
                return Err(
                    StorageError::EntityNotFound("Application quota alarm scope".into()).into(),
                );
            }
        }
        self.db.query_all_raw(statement(
            &format!(
                "SELECT {RECORD_COLUMNS} FROM quota_alarm
                      WHERE rule_id IN (SELECT id FROM quota_alarm_rule WHERE resource=? AND app_id=?)
                      ORDER BY active DESC,opened_at_ms DESC,id LIMIT 50"
            ),
            [scope.resource().as_str().into(), scope.app_id().unwrap_or(0).into()],
        ))
        .await.map_err(StorageError::database)?
        .into_iter()
        .map(|row| StoredAlarm::decode(row).map(|stored| stored.alarm))
        .collect()
    }

    /// Read durable app freshness against the exact currently running sampling clock.
    async fn app_health(
        &self,
        app_id: i32,
        clock: Option<AppAlarmClock>,
        live: Option<(Uuid, QuotaAmount)>,
    ) -> NGResult<QuotaAlarmHealth> {
        let row = self.db.query_one_raw(statement(
            "SELECT monitor_id, monitor_elapsed_ms, sampled_at_ms, history_saturated, owner_id, policy_revision
             FROM quota_alarm_app_sample WHERE app_id=?",
            [app_id.into()],
        )).await.map_err(StorageError::database)?;
        let persistence_unavailable = clock.is_some_and(|clock| clock.persistence_unavailable);
        let Some(row) = row else {
            return Ok(QuotaAlarmHealth {
                persistence_unavailable,
                ..QuotaAlarmHealth::default()
            });
        };
        let monitor_id = row
            .try_get::<String>("", "monitor_id")
            .map_err(StorageError::database)?;
        let elapsed = nonnegative(&row, "monitor_elapsed_ms")?;
        let age = clock
            .filter(|clock| clock.id.to_string() == monitor_id)
            .and_then(|clock| clock.elapsed_ms.checked_sub(elapsed));
        let owner = row
            .try_get::<Option<String>>("", "owner_id")
            .map_err(StorageError::database)?;
        let revision = row
            .try_get::<Option<i64>>("", "policy_revision")
            .map_err(StorageError::database)?;
        let source_available = live.is_some_and(|(id, policy)| {
            owner.as_deref() == Some(&id.to_string()) && signed(policy).ok() == revision
        });
        Ok(QuotaAlarmHealth {
            sampled_at: DateTime::from_timestamp_millis(
                row.try_get("", "sampled_at_ms")
                    .map_err(StorageError::database)?,
            ),
            current: age.is_some_and(|age| age <= AppAlarmClock::MAX_AGE_MS)
                && source_available
                && !persistence_unavailable,
            sample_age_ms: age.map(QuotaAmount),
            persistence_unavailable,
            history_saturated: row
                .try_get("", "history_saturated")
                .map_err(StorageError::database)?,
            source_available,
        })
    }

    /// Keep the original count query and typed storage error for the HTTP action flag.
    async fn app_installed(&self, app_id: i32) -> StorageResult<bool> {
        Ok(App::find_by_id(app_id)
            .count(&self.db)
            .await
            .map_err(StorageError::database)?
            > 0)
    }

    /// Discover deleted application scopes from their retained rules, in bounded keyset pages.
    async fn archived_apps(&self, before_app_id: Option<i32>) -> NGResult<ArchivedAppAlarmPage> {
        let before = before_app_id.map_or(i64::from(i32::MAX) + 1, i64::from);
        let rows = self
            .db
            .query_all_raw(statement(
                "WITH archived AS (
                    SELECT r.app_id FROM quota_alarm_rule r
                     WHERE r.resource='northward_app_queue' AND r.app_id>0 AND r.app_id<?
                       AND NOT EXISTS (SELECT 1 FROM app WHERE app.id=r.app_id)
                     GROUP BY r.app_id ORDER BY r.app_id DESC LIMIT ?
                 )
                 SELECT archived.app_id, (
                    SELECT MAX(a.opened_at_ms)
                      FROM quota_alarm_rule r JOIN quota_alarm a ON a.rule_id=r.id
                     WHERE r.resource='northward_app_queue' AND r.app_id=archived.app_id
                 ) AS last_alarm_opened_ms
                 FROM archived ORDER BY archived.app_id DESC",
                [before.into(), ((ARCHIVE_PAGE_SIZE + 1) as i64).into()],
            ))
            .await
            .map_err(StorageError::database)?;
        let has_more = rows.len() > ARCHIVE_PAGE_SIZE;
        let scopes = rows
            .into_iter()
            .take(ARCHIVE_PAGE_SIZE)
            .map(|row| {
                let last_alarm_opened_at = row
                    .try_get::<Option<i64>>("", "last_alarm_opened_ms")
                    .map_err(StorageError::database)?
                    .map(|millis| {
                        DateTime::from_timestamp_millis(millis).ok_or_else(invalid_record)
                    })
                    .transpose()?;
                Ok(ArchivedAppAlarmScope {
                    app_id: row.try_get("", "app_id").map_err(StorageError::database)?,
                    last_alarm_opened_at,
                })
            })
            .collect::<NGResult<Vec<_>>>()?;
        let next_before_app_id = scopes.last().filter(|_| has_more).map(|scope| scope.app_id);
        Ok(ArchivedAppAlarmPage {
            scopes,
            next_before_app_id,
        })
    }

    async fn rules(&self, scope: QuotaAlarmScope) -> NGResult<Vec<QuotaAlarmRule>> {
        rules_in(&self.db, scope).await
    }

    /// Return the bounded ordered history retained for the exact alarm.
    async fn events(&self, scope: QuotaAlarmScope, id: Uuid) -> NGResult<Vec<QuotaAlarmEvent>> {
        self.db
            .query_all_raw(statement(
                "SELECT sequence,recorded_at_ms,event FROM quota_alarm_event
             WHERE alarm_id IN (
                 SELECT a.id FROM quota_alarm a JOIN quota_alarm_rule r ON r.id=a.rule_id
                 WHERE a.id=? AND r.resource=? AND r.app_id=?
             ) ORDER BY sequence LIMIT 64",
                [
                    id.to_string().into(),
                    scope.resource().as_str().into(),
                    scope.app_id().unwrap_or(0).into(),
                ],
            ))
            .await
            .map_err(StorageError::database)?
            .into_iter()
            .map(decode_event)
            .collect()
    }

    /// Return the newest 50 audited replacements for this original rule.
    async fn rule_events(&self, scope: QuotaAlarmScope, id: i32) -> NGResult<Vec<QuotaAlarmEvent>> {
        self.db.query_all_raw(statement(
            "SELECT sequence,recorded_at_ms,event FROM quota_alarm_rule_event
             WHERE rule_id IN (SELECT id FROM quota_alarm_rule WHERE id=? AND resource=? AND app_id=?)
             ORDER BY sequence DESC LIMIT 50",
            [id.into(), scope.resource().as_str().into(), scope.app_id().unwrap_or(0).into()],
        ))
        .await.map_err(StorageError::database)?
        .into_iter()
        .map(decode_event)
        .collect()
    }
}

/// Read the bounded rule set for the exact requested scope.
pub(super) async fn rules_in(
    db: &impl ConnectionTrait,
    scope: QuotaAlarmScope,
) -> NGResult<Vec<QuotaAlarmRule>> {
    let expected = match scope {
        QuotaAlarmScope::ExtensionStore => EXTENSION_RULE_COUNT,
        QuotaAlarmScope::QuotaManagement => MANAGEMENT_RULE_COUNT,
        QuotaAlarmScope::NorthwardAppQueue { .. } => APP_RULE_COUNT,
    };
    let rows = db
        .query_all_raw(statement(
            &format!(
                "SELECT {RULE_COLUMNS} FROM quota_alarm_rule
                      WHERE resource=? AND app_id=? ORDER BY id LIMIT ?"
            ),
            [
                scope.resource().as_str().into(),
                scope.app_id().unwrap_or(0).into(),
                ((expected + 1) as i64).into(),
            ],
        ))
        .await
        .map_err(StorageError::database)?;
    if rows.is_empty() && scope.app_id().is_some() {
        return Err(StorageError::EntityNotFound("Application quota alarm scope".into()).into());
    }
    if rows.len() != expected {
        return Err(invalid_record());
    }
    rows.into_iter().map(decode_rule).collect()
}

fn decode_event(row: QueryResult) -> NGResult<QuotaAlarmEvent> {
    let event = serde_json::from_str(
        &row.try_get::<String>("", "event")
            .map_err(StorageError::database)?,
    )
    .map_err(|_| invalid_record())?;
    Ok(QuotaAlarmEvent {
        sequence: positive(&row, "sequence")?,
        recorded_at_ms: positive(&row, "recorded_at_ms")?,
        event,
    })
}
