//! Durable, bounded observation of installed northward applications.

use crate::writer::{WriteAdmission, WriteClass, WriteCommand, WriteCommit};
use ng_gateway_runtime::admission::ByteLease;
#[cfg(test)]
#[path = "../../../tests/unit/resource_alarm/app_queue.rs"]
mod tests;

use super::{
    active_alarms, append_event, decode_metric, decode_rule, decode_severity, invalid_record,
    nonnegative, observe_rule, positive, signed, statement, AppAlarmSweepCursor, RuleObservation,
    SqliteQuotaAlarms, StoredAlarm, TransitionSource, APP_PAGE_SIZE, APP_RULE_COUNT, RULE_COLUMNS,
};
use chrono::{DateTime, Utc};
use ng_gateway_domain::{
    domain::{
        resource_alarm::{
            AppAlarmClock, AppQuotaAlarmNotification, QuotaAlarmEvidence, QuotaAlarmPriorSample,
            QuotaAlarmResource, QuotaAlarmRule,
        },
        resource_quota::{northward_app_queue::NorthwardAppQueueSnapshot, QuotaAmount},
    },
    error::{storage::StorageError, NGError, NGResult},
};
use sea_orm::{
    ConnectionTrait, DatabaseConnection, DatabaseTransaction, QueryResult, TransactionTrait,
};
use std::{collections::BTreeMap, mem};

impl SqliteQuotaAlarms {
    /// Commit one bounded app page from the current sweep and return its continuation.
    pub async fn observe_app_page(
        &self,
        cursor: Option<AppAlarmSweepCursor>,
        clock: AppAlarmClock,
        mut sample_app: impl FnMut(i32) -> Option<NorthwardAppQueueSnapshot> + Send,
    ) -> NGResult<Option<AppAlarmSweepCursor>> {
        let txn = self.db.begin().await.map_err(StorageError::database)?;
        let (after_app, through_app) = match cursor {
            Some(cursor) => (cursor.after_app, cursor.through_app),
            None => {
                let row = txn
                    .query_one_raw(statement(
                        "SELECT COALESCE(MAX(id), 0) AS last_app FROM app",
                        [],
                    ))
                    .await
                    .map_err(StorageError::database)?
                    .ok_or_else(invalid_record)?;
                (
                    0,
                    row.try_get::<i32>("", "last_app")
                        .map_err(StorageError::database)?,
                )
            }
        };
        let mut apps = txn
            .query_all_raw(statement(
                "SELECT app.id AS id
               FROM app
              WHERE app.id>? AND app.id<=? ORDER BY app.id LIMIT ?",
                [
                    after_app.into(),
                    through_app.into(),
                    ((APP_PAGE_SIZE + 1) as i64).into(),
                ],
            ))
            .await
            .map_err(StorageError::database)?;

        let more = apps.len() > APP_PAGE_SIZE;
        if more {
            apps.pop();
        }
        let ids = apps
            .iter()
            .map(|row| row.try_get::<i32>("", "id").map_err(StorageError::database))
            .collect::<Result<Vec<_>, _>>()?;
        txn.commit().await.map_err(StorageError::database)?;
        let Some(&page_end) = ids.last() else {
            return Ok(None);
        };
        let bytes = ids
            .len()
            .saturating_mul(mem::size_of::<(i32, Option<NorthwardAppQueueSnapshot>)>());
        self.writer
            .submit(
                WriteAdmission {
                    class: WriteClass::Maintenance,
                    bytes,
                    work: ids.len().saturating_mul(APP_RULE_COUNT).max(1),
                    deadline: None,
                },
                || {
                    let credit = self.writer.retain_input(bytes)?;
                    let mut samples = Vec::new();
                    samples
                        .try_reserve_exact(ids.len())
                        .map_err(|_| NGError::DataAdmission)?;
                    for id in ids {
                        samples.push((id, sample_app(id)));
                    }
                    Ok(AppPage {
                        after_app,
                        page_end,
                        clock,
                        samples,
                        _credit: credit,
                    })
                },
            )
            .await?;
        Ok(more.then_some(AppAlarmSweepCursor {
            after_app: page_end,
            through_app,
        }))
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
        .await
        .map_err(StorageError::database)?;
        db.execute_raw(statement(
            "DELETE FROM quota_alarm_rule WHERE app_id=?
              AND NOT EXISTS (
                  SELECT 1 FROM quota_alarm_rule r JOIN quota_alarm a ON a.rule_id=r.id WHERE r.app_id=?
              ) AND NOT EXISTS (
                  SELECT 1 FROM quota_alarm_rule r JOIN quota_alarm_rule_event e ON e.rule_id=r.id WHERE r.app_id=?
              )",
            [app_id.into(), app_id.into(), app_id.into()],
        )).await.map_err(StorageError::database)?;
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
        .await
        .map_err(StorageError::database)?;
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
    let monitor = row
        .try_get::<Option<String>>("", "monitor_id")
        .map_err(StorageError::database)?;
    let elapsed = row
        .try_get::<Option<i64>>("", "monitor_elapsed_ms")
        .map_err(StorageError::database)?
        .and_then(|value| u64::try_from(value).ok())
        .and_then(|value| clock.elapsed_ms.checked_sub(value));
    if monitor.as_deref() != Some(&clock.id.to_string())
        || !elapsed.is_some_and(|age| age != 0 && age <= AppAlarmClock::MAX_AGE_MS)
        || row
            .try_get::<Option<String>>("", "owner_id")
            .map_err(StorageError::database)?
            .as_deref()
            != Some(&sample.owner_id.to_string())
        || row
            .try_get::<Option<i64>>("", "policy_revision")
            .map_err(StorageError::database)?
            != Some(signed(sample.configuration_revision)?)
    {
        return Ok(None);
    }
    let uptime = nonnegative(row, "owner_uptime_ms")?;
    if uptime >= sample.owner_uptime_ms.0 {
        return Ok(None);
    }
    let refusals: u64 = row
        .try_get::<String>("", "refusals_total")
        .map_err(StorageError::database)?
        .parse()
        .map_err(|_| invalid_record())?;
    let progress_handoffs = row
        .try_get::<Option<String>>("", "progress_handoffs")
        .map_err(StorageError::database)?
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
    .await
    .map_err(StorageError::database)?;
    Ok(())
}

impl SqliteQuotaAlarms {
    /// Publish one grouped view of durably committed samples after the observer's page slice.
    pub async fn app_notifications(
        &self,
        clock: AppAlarmClock,
    ) -> NGResult<Vec<AppQuotaAlarmNotification>> {
        // Use the indexed epoch/time range after the sampled pages have committed.
        // Group only the known metrics. Neither app IDs nor owner UUIDs become series labels.
        let rows = self.db.query_all_raw(statement(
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
    )).await.map_err(StorageError::database)?;
        if rows.len() > APP_RULE_COUNT {
            return Err(invalid_record());
        }
        rows.into_iter()
            .map(|row| {
                Ok(AppQuotaAlarmNotification {
                    metric: decode_metric(
                        row.try_get("", "metric").map_err(StorageError::database)?,
                    )?,
                    severity: decode_severity(
                        row.try_get("", "severity")
                            .map_err(StorageError::database)?,
                    )?,
                    firing: row.try_get("", "firing").map_err(StorageError::database)?,
                    silenced: row
                        .try_get("", "silenced")
                        .map_err(StorageError::database)?,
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

struct AppPage {
    after_app: i32,
    page_end: i32,
    clock: AppAlarmClock,
    samples: Vec<(i32, Option<NorthwardAppQueueSnapshot>)>,
    _credit: ByteLease,
}
#[async_trait::async_trait]
impl WriteCommand for AppPage {
    type Output = ();
    type Error = NGError;
    async fn execute(self, db: &DatabaseConnection, commit: WriteCommit) -> NGResult<()> {
        let Self {
            after_app,
            page_end,
            clock,
            mut samples,
            _credit,
        } = self;
        let txn = db.begin().await.map_err(StorageError::database)?;
        let result: NGResult<()> = async {
            let apps = txn
                .query_all_raw(statement(
                    "SELECT app.id, app.status, app.desired_revision, app.applied_revision,
                    app.configuration_state, s.monitor_id, s.monitor_elapsed_ms,
                    s.owner_id, s.owner_uptime_ms, s.policy_revision, s.refusals_total,
                    s.progress_handoffs, s.history_saturated
               FROM app LEFT JOIN quota_alarm_app_sample s ON s.app_id=app.id
              WHERE app.id>? AND app.id<=? ORDER BY app.id LIMIT ?",
                    [
                        after_app.into(),
                        page_end.into(),
                        ((APP_PAGE_SIZE + 1) as i64).into(),
                    ],
                ))
                .await
                .map_err(StorageError::database)?;

            let last_app = apps
                .last()
                .map(|row| row.try_get("", "id"))
                .transpose()
                .map_err(StorageError::database)?;
            if let Some(last_app) = last_app {
                let first_app = after_app.checked_add(1).ok_or_else(invalid_record)?;
                let mut active = active_alarms(&txn, first_app, last_app).await?;
                let mut rules = app_rules(&txn, first_app, last_app).await?;
                for row in apps {
                    let app_id = row.try_get("", "id").map_err(StorageError::database)?;
                    let desired = positive(&row, "desired_revision")?;
                    let retired = row
                        .try_get::<i16>("", "status")
                        .map_err(StorageError::database)?
                        == 1
                        && row
                            .try_get::<String>("", "configuration_state")
                            .map_err(StorageError::database)?
                            == "disabled"
                        && row
                            .try_get::<Option<i64>>("", "applied_revision")
                            .map_err(StorageError::database)?
                            == Some(signed(desired)?);
                    let sample = samples
                        .binary_search_by_key(&app_id, |(id, _)| *id)
                        .ok()
                        .and_then(|index| samples[index].1.take())
                        .filter(|sample| sample.configuration_revision.0 <= desired.0);
                    let observed = sample.as_ref().map(|sample| (sample, app_refusals(sample)));
                    let mut saturated = row
                        .try_get::<Option<bool>>("", "history_saturated")
                        .map_err(StorageError::database)?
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
                            let evidence = QuotaAlarmEvidence::app_queue(
                                rule, sample, prior, desired, refusals,
                            );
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

            Ok(())
        }
        .await;
        commit.conclude(txn, result).await
    }
}
