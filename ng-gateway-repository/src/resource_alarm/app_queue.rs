//! Durable, bounded observation of installed northward applications.

#[cfg(test)]
#[path = "../../tests/unit/resource_alarm/app_queue/mod.rs"]
mod tests;

use super::{
    active_alarms, append_event, decode_metric, decode_rule, decode_severity, invalid_record,
    nonnegative, observe_rule, positive, signed, statement, AppAlarmSweepCursor, QuotaAlarmStore,
    RuleObservation, StoredAlarm, TransitionSource, APP_PAGE_SIZE, APP_RULE_COUNT, RULE_COLUMNS,
};
use chrono::{DateTime, Utc};
use ng_gateway_error::NGResult;
use ng_gateway_models::domain::{
    resource_alarm::{
        AppAlarmClock, AppQuotaAlarmNotification, ArchivedAppAlarmPage, ArchivedAppAlarmScope,
        QuotaAlarmEvidence, QuotaAlarmHealth, QuotaAlarmPriorSample, QuotaAlarmResource,
        QuotaAlarmRule,
    },
    resource_quota::{northward_app_queue::NorthwardAppQueueSnapshot, QuotaAmount},
};
use sea_orm::{
    ConnectionTrait, DatabaseConnection, DatabaseTransaction, QueryResult, TransactionTrait,
};
use std::collections::BTreeMap;
use uuid::Uuid;

const ARCHIVE_PAGE_SIZE: usize = 20;

impl QuotaAlarmStore {
    /// Discover deleted application scopes from their retained rules, in bounded keyset pages.
    pub async fn archived_apps(
        db: &DatabaseConnection,
        before_app_id: Option<i32>,
    ) -> NGResult<ArchivedAppAlarmPage> {
        let before = before_app_id.map_or(i64::from(i32::MAX) + 1, i64::from);
        let rows = db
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
            .await?;
        let has_more = rows.len() > ARCHIVE_PAGE_SIZE;
        let scopes = rows
            .into_iter()
            .take(ARCHIVE_PAGE_SIZE)
            .map(|row| {
                let last_alarm_opened_at = row
                    .try_get::<Option<i64>>("", "last_alarm_opened_ms")?
                    .map(|millis| {
                        DateTime::from_timestamp_millis(millis).ok_or_else(invalid_record)
                    })
                    .transpose()?;
                Ok(ArchivedAppAlarmScope {
                    app_id: row.try_get("", "app_id")?,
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

    /// Commit one bounded app page from the current sweep and return its continuation.
    pub async fn observe_app_page(
        db: &DatabaseConnection,
        cursor: Option<AppAlarmSweepCursor>,
        clock: AppAlarmClock,
        mut sample_app: impl FnMut(i32) -> Option<NorthwardAppQueueSnapshot> + Send,
    ) -> NGResult<Option<AppAlarmSweepCursor>> {
        let txn = db.begin().await?;
        let (after_app, through_app) = match cursor {
            Some(cursor) => (cursor.after_app, cursor.through_app),
            None => {
                let row = txn
                    .query_one_raw(statement(
                        "SELECT COALESCE(MAX(id), 0) AS last_app FROM app",
                        [],
                    ))
                    .await?
                    .ok_or_else(invalid_record)?;
                (0, row.try_get::<i32>("", "last_app")?)
            }
        };
        let mut apps = txn
            .query_all_raw(statement(
                "SELECT app.id, app.status, app.desired_revision, app.applied_revision,
                    app.configuration_state, s.monitor_id, s.monitor_elapsed_ms,
                    s.owner_id, s.owner_uptime_ms, s.policy_revision, s.refusals_total,
                    s.progress_handoffs, s.history_saturated
               FROM app LEFT JOIN quota_alarm_app_sample s ON s.app_id=app.id
              WHERE app.id>? AND app.id<=? ORDER BY app.id LIMIT ?",
                [
                    after_app.into(),
                    through_app.into(),
                    ((APP_PAGE_SIZE + 1) as i64).into(),
                ],
            ))
            .await?;
        let more = apps.len() > APP_PAGE_SIZE;
        if more {
            apps.pop();
        }
        let last_app = apps.last().map(|row| row.try_get("", "id")).transpose()?;
        if let Some(last_app) = last_app {
            let first_app = after_app.checked_add(1).ok_or_else(invalid_record)?;
            let mut active = active_alarms(&txn, first_app, last_app).await?;
            let mut rules = app_rules(&txn, first_app, last_app).await?;
            for row in apps {
                let app_id = row.try_get("", "id")?;
                let desired = positive(&row, "desired_revision")?;
                let retired = row.try_get::<i16>("", "status")? == 1
                    && row.try_get::<String>("", "configuration_state")? == "disabled"
                    && row.try_get::<Option<i64>>("", "applied_revision")?
                        == Some(signed(desired)?);
                let sample = sample_app(app_id)
                    .filter(|sample| sample.configuration_revision.0 <= desired.0);
                let observed = sample.as_ref().map(|sample| (sample, app_refusals(sample)));
                let mut saturated = row
                    .try_get::<Option<bool>>("", "history_saturated")?
                    .unwrap_or(false);
                let scope_rules = rules
                    .remove(&app_id)
                    .filter(|rules| rules.len() == APP_RULE_COUNT)
                    .ok_or_else(invalid_record)?;
                if let Some((sample, refusals)) = observed {
                    if sample.app_id != app_id || sample.owner_id.is_nil() {
                        return Err(invalid_record());
                    }
                    let prior = app_prior(&row, sample, clock)?;
                    let progress = sample.progress;
                    let completions = progress.completions;
                    let source = TransitionSource::NorthwardAppQueue {
                        resource: QuotaAlarmResource::NorthwardAppQueue,
                        app_id,
                        desired_revision: desired,
                        refusals_total: refusals,
                        broker_acknowledged: completions.broker_acknowledged,
                        transport_flushed: completions.transport_flushed,
                        applied_locally: completions.applied_locally,
                        has_pending_work: progress.has_pending_work,
                        no_progress_age_ms: progress.no_progress_age_ms,
                        last_completion_age_ms: progress.last_completion_age_ms,
                    };
                    for rule in &scope_rules {
                        let evidence =
                            QuotaAlarmEvidence::app_queue(rule, sample, prior, desired, refusals);
                        let (_, refused) = observe_rule(
                            &txn,
                            rule,
                            active.remove(&rule.id),
                            RuleObservation {
                                evidence,
                                policy_revision: sample.configuration_revision,
                                source,
                            },
                        )
                        .await?;
                        saturated |= refused;
                    }
                } else if retired {
                    let at = Utc::now();
                    for rule in &scope_rules {
                        if let Some(alarm) = active.remove(&rule.id) {
                            retire_alarm(&txn, alarm, app_id, at).await?;
                        }
                    }
                }
                record_app_sample(&txn, app_id, observed, clock, saturated).await?;
            }
        }
        let next = if more {
            Some(AppAlarmSweepCursor {
                after_app: last_app.ok_or_else(invalid_record)?,
                through_app,
            })
        } else {
            None
        };
        txn.commit().await?;
        Ok(next)
    }

    /// Read durable app freshness against the exact currently running sampling clock.
    pub async fn app_health(
        db: &DatabaseConnection,
        app_id: i32,
        clock: Option<AppAlarmClock>,
        live: Option<(Uuid, QuotaAmount)>,
    ) -> NGResult<QuotaAlarmHealth> {
        let row = db.query_one_raw(statement(
            "SELECT monitor_id, monitor_elapsed_ms, sampled_at_ms, history_saturated, owner_id, policy_revision
             FROM quota_alarm_app_sample WHERE app_id=?",
            [app_id.into()],
        )).await?;
        let persistence_unavailable = clock.is_some_and(|clock| clock.persistence_unavailable);
        let Some(row) = row else {
            return Ok(QuotaAlarmHealth {
                persistence_unavailable,
                ..QuotaAlarmHealth::default()
            });
        };
        let monitor_id = row.try_get::<String>("", "monitor_id")?;
        let elapsed = nonnegative(&row, "monitor_elapsed_ms")?;
        let age = clock
            .filter(|clock| clock.id.to_string() == monitor_id)
            .and_then(|clock| clock.elapsed_ms.checked_sub(elapsed));
        let owner = row.try_get::<Option<String>>("", "owner_id")?;
        let revision = row.try_get::<Option<i64>>("", "policy_revision")?;
        let source_available = live.is_some_and(|(id, policy)| {
            owner.as_deref() == Some(&id.to_string()) && signed(policy).ok() == revision
        });
        Ok(QuotaAlarmHealth {
            sampled_at: DateTime::from_timestamp_millis(row.try_get("", "sampled_at_ms")?),
            current: age.is_some_and(|age| age <= AppAlarmClock::MAX_AGE_MS)
                && source_available
                && !persistence_unavailable,
            sample_age_ms: age.map(QuotaAmount),
            persistence_unavailable,
            history_saturated: row.try_get("", "history_saturated")?,
            source_available,
        })
    }

    /// Close active alarms only after app retirement is confirmed and delete the live sample.
    /// All previously recorded incidents and edits survive for scoped historical queries.
    pub(crate) async fn archive_app(db: &DatabaseTransaction, app_id: i32) -> NGResult<()> {
        let at = Utc::now();
        for alarm in active_alarms(db, app_id, app_id).await?.into_values() {
            retire_alarm(db, alarm, app_id, at).await?;
        }
        db.execute_raw(statement(
            "DELETE FROM quota_alarm_app_sample WHERE app_id=?",
            [app_id.into()],
        ))
        .await?;
        db.execute_raw(statement(
            "DELETE FROM quota_alarm_rule WHERE app_id=?
              AND NOT EXISTS (
                  SELECT 1 FROM quota_alarm_rule r JOIN quota_alarm a ON a.rule_id=r.id WHERE r.app_id=?
              ) AND NOT EXISTS (
                  SELECT 1 FROM quota_alarm_rule r JOIN quota_alarm_rule_event e ON e.rule_id=r.id WHERE r.app_id=?
              )",
            [app_id.into(), app_id.into(), app_id.into()],
        )).await?;
        Ok(())
    }
}

async fn app_rules(
    db: &DatabaseTransaction,
    first_app: i32,
    last_app: i32,
) -> NGResult<BTreeMap<i32, Vec<QuotaAlarmRule>>> {
    let rows = db
        .query_all_raw(statement(
            &format!(
                "SELECT {RULE_COLUMNS} FROM quota_alarm_rule
                  WHERE app_id IN (SELECT id FROM app WHERE id BETWEEN ? AND ?)
                  ORDER BY app_id,id LIMIT ?"
            ),
            [
                first_app.into(),
                last_app.into(),
                ((APP_PAGE_SIZE * APP_RULE_COUNT + 1) as i64).into(),
            ],
        ))
        .await?;
    if rows.len() > APP_PAGE_SIZE * APP_RULE_COUNT {
        return Err(invalid_record());
    }
    let mut rules = BTreeMap::<i32, Vec<_>>::new();
    for row in rows {
        let rule = decode_rule(row)?;
        let app_id = rule.scope.app_id().ok_or_else(invalid_record)?;
        rules.entry(app_id).or_default().push(rule);
    }
    Ok(rules)
}

fn app_refusals(sample: &NorthwardAppQueueSnapshot) -> QuotaAmount {
    let retained = sample.retention.refusals;
    let physical = sample.retention.ordinary_admission_refusals;
    QuotaAmount(
        [
            retained.latest_slots,
            retained.ordinary_events,
            retained.ordinary_retained_bytes,
            retained.lifecycle_devices,
            retained.reply_slots,
            retained.reply_retained_bytes,
            physical.mailbox_full,
            physical.mailbox_wait_elapsed,
            physical.disconnected_buffer_full,
        ]
        .into_iter()
        .fold(0_u64, |total, counter| total.saturating_add(counter.0)),
    )
}

fn app_prior(
    row: &QueryResult,
    sample: &NorthwardAppQueueSnapshot,
    clock: AppAlarmClock,
) -> NGResult<Option<QuotaAlarmPriorSample>> {
    let monitor = row.try_get::<Option<String>>("", "monitor_id")?;
    let elapsed = row
        .try_get::<Option<i64>>("", "monitor_elapsed_ms")?
        .and_then(|value| u64::try_from(value).ok())
        .and_then(|value| clock.elapsed_ms.checked_sub(value));
    if monitor.as_deref() != Some(&clock.id.to_string())
        || !elapsed.is_some_and(|age| age != 0 && age <= AppAlarmClock::MAX_AGE_MS)
        || row.try_get::<Option<String>>("", "owner_id")?.as_deref()
            != Some(&sample.owner_id.to_string())
        || row.try_get::<Option<i64>>("", "policy_revision")?
            != Some(signed(sample.configuration_revision)?)
    {
        return Ok(None);
    }
    let uptime = nonnegative(row, "owner_uptime_ms")?;
    if uptime >= sample.owner_uptime_ms.0 {
        return Ok(None);
    }
    let refusals: u64 = row
        .try_get::<String>("", "refusals_total")?
        .parse()
        .map_err(|_| invalid_record())?;
    let progress_handoffs = row
        .try_get::<Option<String>>("", "progress_handoffs")?
        .map(|value| value.parse().map(QuotaAmount).map_err(|_| invalid_record()))
        .transpose()?;
    Ok(Some(QuotaAlarmPriorSample::new(
        sample.owner_id,
        QuotaAmount(uptime),
        QuotaAmount(refusals),
        progress_handoffs,
    )))
}

async fn record_app_sample(
    db: &DatabaseTransaction,
    app_id: i32,
    sample: Option<(&NorthwardAppQueueSnapshot, QuotaAmount)>,
    clock: AppAlarmClock,
    history_saturated: bool,
) -> NGResult<()> {
    let at = sample
        .map(|(sample, _)| sample.sampled_at)
        .unwrap_or_else(Utc::now);
    let revision = sample
        .map(|(sample, _)| signed(sample.configuration_revision))
        .transpose()?;
    let uptime = sample
        .map(|(sample, _)| signed(sample.owner_uptime_ms))
        .transpose()?;
    let progress_handoffs = sample.and_then(|(sample, _)| {
        (sample.accepting && sample.progress.no_progress_pressure().is_some())
            .then(|| sample.progress.completions.total().0.to_string())
    });
    db.execute_raw(statement(
        "INSERT INTO quota_alarm_app_sample
             (app_id,monitor_id,monitor_elapsed_ms,sampled_at_ms,history_saturated,
              owner_id,policy_revision,owner_uptime_ms,refusals_total,progress_handoffs)
         VALUES (?,?,?,?,?,?,?,?,?,?)
         ON CONFLICT(app_id) DO UPDATE SET
             monitor_id=excluded.monitor_id,monitor_elapsed_ms=excluded.monitor_elapsed_ms,
             sampled_at_ms=excluded.sampled_at_ms,history_saturated=excluded.history_saturated,
             owner_id=excluded.owner_id,policy_revision=excluded.policy_revision,
             owner_uptime_ms=excluded.owner_uptime_ms,refusals_total=excluded.refusals_total,
             progress_handoffs=excluded.progress_handoffs",
        [
            app_id.into(),
            clock.id.to_string().into(),
            signed(QuotaAmount(clock.elapsed_ms))?.into(),
            at.timestamp_millis().into(),
            history_saturated.into(),
            sample.map(|(sample, _)| sample.owner_id.to_string()).into(),
            revision.into(),
            uptime.into(),
            sample.map(|(_, refusals)| refusals.0.to_string()).into(),
            progress_handoffs.into(),
        ],
    ))
    .await?;
    Ok(())
}

impl QuotaAlarmStore {
    /// Publish one grouped view of durably committed samples after the observer's page slice.
    pub async fn app_notifications(
        db: &DatabaseConnection,
        clock: AppAlarmClock,
    ) -> NGResult<Vec<AppQuotaAlarmNotification>> {
        // Use the indexed epoch/time range after the sampled pages have committed.
        // Group only the known metrics. Neither app IDs nor owner UUIDs become series labels.
        let rows = db.query_all_raw(statement(
        "SELECT metric,severity,1 AS firing,MIN(silenced) AS silenced
         FROM (
            SELECT r.metric,r.severity,
                   COALESCE(unixepoch(json_extract(a.record,'$.silencedUntil'),'subsec')*1000>?,0) AS silenced
              FROM quota_alarm_app_sample s
              JOIN app ON app.id=s.app_id
              JOIN quota_alarm_rule r ON r.app_id=s.app_id AND r.resource='northward_app_queue'
              JOIN quota_alarm a ON a.rule_id=r.id AND a.active=1
             WHERE s.monitor_id=? AND s.monitor_elapsed_ms>=? AND s.owner_id IS NOT NULL
               AND json_extract(a.record,'$.ownerId')=s.owner_id
               AND json_extract(a.record,'$.ruleRevision')=CAST(r.revision AS TEXT)
               AND (app.configuration_state<>'active' OR s.policy_revision=app.applied_revision)
               AND NOT (app.status=1 AND app.configuration_state='disabled')
               AND json_extract(a.record,'$.phase') IN ('FIRING','ACKNOWLEDGED') AND r.enabled=1
         ) GROUP BY metric,severity LIMIT ?",
        [Utc::now().timestamp_millis().into(), clock.id.to_string().into(),
         signed(QuotaAmount(clock.elapsed_ms.saturating_sub(AppAlarmClock::MAX_AGE_MS)))?.into(),
         ((APP_RULE_COUNT + 1) as i64).into()],
    )).await?;
        if rows.len() > APP_RULE_COUNT {
            return Err(invalid_record());
        }
        rows.into_iter()
            .map(|row| {
                Ok(AppQuotaAlarmNotification {
                    metric: decode_metric(row.try_get("", "metric")?)?,
                    severity: decode_severity(row.try_get("", "severity")?)?,
                    firing: row.try_get("", "firing")?,
                    silenced: row.try_get("", "silenced")?,
                })
            })
            .collect()
    }
}

async fn retire_alarm(
    db: &DatabaseTransaction,
    mut alarm: StoredAlarm,
    app_id: i32,
    at: DateTime<Utc>,
) -> NGResult<()> {
    let previous = alarm.alarm.phase;
    if !alarm.alarm.retire_scope(at) {
        return Err(invalid_record());
    }
    alarm.save(db).await?;
    append_event(
        db,
        alarm.alarm.id,
        at,
        &serde_json::json!({
            "kind": "scope_retired",
            "phase": alarm.alarm.phase,
            "previous": previous,
            "appId": app_id,
            "ownerId": alarm.alarm.owner_id,
        }),
    )
    .await
}
