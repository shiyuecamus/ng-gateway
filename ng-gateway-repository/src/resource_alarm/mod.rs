//! Persist quota alarms and the recovery evidence of their actual admission owners.

mod app_queue;
mod read;

#[cfg(test)]
#[path = "../../tests/unit/resource_alarm/reads.rs"]
mod read_tests;

use crate::{
    persistence::resource_quota::unresolved_in,
    writer::{SqliteWriter, WriteAdmission, WriteClass, WriteCommand, WriteCommit},
};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use ng_gateway_domain::{
    domain::{
        resource_alarm::{
            ExtensionStoreAlarmJournalFacts, QuotaAlarm, QuotaAlarmAction, QuotaAlarmEvidence,
            QuotaAlarmMetric, QuotaAlarmNotification, QuotaAlarmPhase, QuotaAlarmPriorSample,
            QuotaAlarmResource, QuotaAlarmRule, QuotaAlarmRuleEdit, QuotaAlarmScope,
            QuotaAlarmSeverity,
        },
        resource_quota::{
            web_http_ingress::QuotaManagementSnapshot, ExtensionStoreQuotaPatch,
            ExtensionStoreQuotaSnapshot, ExtensionStoreRefusal, QuotaAmount, QuotaChangePhase,
        },
    },
    error::{storage::StorageError, NGError, NGResult},
    ports::{quota_alarm::QuotaAlarmWriter, runtime_quotas::QuotaPublicationGrant},
    settings::ExtensionStoreSettings,
};
use ng_gateway_runtime::admission::ByteLease;
use sea_orm::{
    ConnectionTrait, DatabaseBackend, DatabaseConnection, DatabaseTransaction, QueryResult,
    Statement, TransactionTrait, Value,
};
use serde::Serialize;
use std::{collections::BTreeMap, mem, sync::Arc};
use uuid::Uuid;

/// Bound one scope's historical records without aging out active recovery evidence.
const MAX_ALARMS: i64 = 2048;
const MAX_RULE_EVENTS: i64 = 1024;
const OPERATOR_EVENT_BOUND: i64 = 61;
const EXTENSION_RULE_COUNT: usize = 9;
const MANAGEMENT_RULE_COUNT: usize = 1;
const RULE_COUNT: usize = EXTENSION_RULE_COUNT + MANAGEMENT_RULE_COUNT;
const APP_RULE_COUNT: usize = 5;
const APP_PAGE_SIZE: usize = 32;
const APP_ARCHIVE_LIMIT: i64 = 32768;
const RULE_COLUMNS: &str =
    "id, resource, app_id, revision, metric, severity, enabled, high_threshold,
     clear_threshold, fire_after_ms, recover_after_ms";
const RECORD_COLUMNS: &str = "id, rule_id, active, revision, record";

/// SQLite owns the history and exact rule revision on the process-installed alarm pool.
pub struct SqliteQuotaAlarms {
    db: DatabaseConnection,
    writer: Arc<SqliteWriter>,
}

impl SqliteQuotaAlarms {
    pub(crate) fn new(db: DatabaseConnection, writer: Arc<SqliteWriter>) -> Self {
        Self { db, writer }
    }
}

/// Whether a successful durability cycle reached the separate history admission bound.
pub struct AlarmObservation {
    /// ExtensionStore refused a new history row.
    pub extension_history_saturated: bool,
    /// Independent management refused a new history row.
    pub management_history_saturated: bool,
    /// The management owner supplied a current refusal rate in this transaction.
    pub management_current: bool,
    /// Exact current rule states after durable commit.
    pub notifications: Vec<QuotaAlarmNotification>,
}

/// Continuation of a sweep through the applications present when its first page started.
#[derive(Clone, Copy)]
pub struct AppAlarmSweepCursor {
    after_app: i32,
    through_app: i32,
}

impl SqliteQuotaAlarms {
    /// Check the complete fixed rule catalogue during normal activation.
    pub async fn verify(&self) -> NGResult<()> {
        Self::all_rules(&self.db).await.map(|_| ())
    }

    async fn all_rules(db: &impl ConnectionTrait) -> NGResult<Vec<QuotaAlarmRule>> {
        let rows = db
            .query_all_raw(statement(
                &format!(
                    "SELECT {RULE_COLUMNS} FROM quota_alarm_rule
                          WHERE app_id=0 ORDER BY id LIMIT ?"
                ),
                [(RULE_COUNT as i64 + 1).into()],
            ))
            .await
            .map_err(StorageError::database)?;
        if rows.len() != RULE_COUNT {
            return Err(invalid_record());
        }
        let rules: Vec<_> = rows.into_iter().map(decode_rule).collect::<NGResult<_>>()?;
        if rules
            .iter()
            .filter(|rule| rule.scope == QuotaAlarmScope::ExtensionStore)
            .count()
            != EXTENSION_RULE_COUNT
        {
            return Err(invalid_record());
        }
        Ok(rules)
    }
}

#[async_trait]
impl QuotaAlarmWriter for SqliteQuotaAlarms {
    /// Replace one rule under its original revision and audit the exact before and after policy.
    async fn edit_rule(
        &self,
        scope: QuotaAlarmScope,
        edit: QuotaAlarmRuleEdit,
        actor_id: i32,
        grant: &QuotaPublicationGrant,
    ) -> NGResult<QuotaAlarmRule> {
        let bytes = 0;
        self.writer
            .submit(
                WriteAdmission {
                    class: WriteClass::Application,
                    bytes,
                    work: 4,
                    deadline: None,
                },
                || {
                    Ok(EditRule {
                        scope,
                        edit,
                        actor_id,
                        grant: grant.clone(),
                        _credit: self.writer.retain_input(bytes)?,
                    })
                },
            )
            .await
    }

    /// Acknowledge or silence exactly one current alarm. Recovery remains an observer decision.
    async fn administer(
        &self,
        scope: QuotaAlarmScope,
        id: Uuid,
        action: QuotaAlarmAction,
        actor_id: i32,
        grant: &QuotaPublicationGrant,
    ) -> NGResult<QuotaAlarm> {
        let bytes = action.reason.capacity();
        self.writer
            .submit(
                WriteAdmission {
                    class: WriteClass::Application,
                    bytes,
                    work: 4,
                    deadline: None,
                },
                || {
                    Ok(Administer {
                        scope,
                        id,
                        action,
                        actor_id,
                        grant: grant.clone(),
                        _credit: self.writer.retain_input(bytes)?,
                    })
                },
            )
            .await
    }
}

impl SqliteQuotaAlarms {
    /// Each owner advances its own alarm series inside the same bounded transaction.
    /// A scheduling or storage gap cannot count toward continuous pressure or recovery.
    pub async fn observe(
        &self,
        sample: ExtensionStoreQuotaSnapshot,
        prior: Option<QuotaAlarmPriorSample>,
        source_policy: Option<ExtensionStoreSettings>,
        management: Option<(QuotaManagementSnapshot, Option<QuotaAlarmPriorSample>)>,
    ) -> NGResult<AlarmObservation> {
        let bytes = sample
            .recent_refusals
            .capacity()
            .saturating_mul(mem::size_of::<ExtensionStoreRefusal>());
        self.writer
            .submit(
                WriteAdmission {
                    class: WriteClass::Maintenance,
                    bytes,
                    work: RULE_COUNT * 6,
                    deadline: None,
                },
                || {
                    Ok(Observe {
                        sample,
                        prior,
                        source_policy,
                        management,
                        _credit: self.writer.retain_input(bytes)?,
                    })
                },
            )
            .await
    }
}

/// The persisted revision CAS protects transitions from operator updates in the same row.
struct StoredAlarm {
    alarm: QuotaAlarm,
    revision: i64,
}

impl StoredAlarm {
    fn decode(row: QueryResult) -> NGResult<Self> {
        let alarm: QuotaAlarm = serde_json::from_str(
            &row.try_get::<String>("", "record")
                .map_err(StorageError::database)?,
        )
        .map_err(|_| invalid_record())?;
        let active = row
            .try_get::<i32>("", "active")
            .map_err(StorageError::database)?;
        let revision = row
            .try_get::<i64>("", "revision")
            .map_err(StorageError::database)?;
        if alarm.id.is_nil()
            || alarm.id.to_string()
                != row
                    .try_get::<String>("", "id")
                    .map_err(StorageError::database)?
            || alarm.rule_id
                != row
                    .try_get::<i32>("", "rule_id")
                    .map_err(StorageError::database)?
            || active != i32::from(alarm.phase.is_active())
            || revision <= 0
        {
            return Err(invalid_record());
        }
        Ok(Self { alarm, revision })
    }

    async fn save(&mut self, transaction: &DatabaseTransaction) -> NGResult<()> {
        let next = self.revision.checked_add(1).ok_or_else(invalid_record)?;
        let record = serde_json::to_string(&self.alarm).map_err(|_| invalid_record())?;
        let changed = transaction
            .execute_raw(statement(
                "UPDATE quota_alarm SET active=?, revision=?, record=?
                 WHERE id=? AND revision=?",
                [
                    i32::from(self.alarm.phase.is_active()).into(),
                    next.into(),
                    record.into(),
                    self.alarm.id.to_string().into(),
                    self.revision.into(),
                ],
            ))
            .await
            .map_err(StorageError::database)?;
        if changed.rows_affected() != 1 {
            return Err(NGError::ConfigurationConflict(
                "The active resource alarm was updated concurrently".into(),
            ));
        }
        self.revision = next;
        Ok(())
    }
}

async fn active_alarms(
    db: &DatabaseTransaction,
    first_app: i32,
    last_app: i32,
) -> NGResult<BTreeMap<i32, StoredAlarm>> {
    let limit = if last_app == 0 {
        RULE_COUNT
    } else {
        APP_PAGE_SIZE * APP_RULE_COUNT
    };
    let rows = db
        .query_all_raw(statement(
            &format!(
                "SELECT {RECORD_COLUMNS} FROM quota_alarm WHERE active=1 AND rule_id IN (
                         SELECT id FROM quota_alarm_rule WHERE app_id IN (
                             SELECT 0 WHERE ?=0
                             UNION ALL SELECT id FROM app WHERE id BETWEEN ? AND ?
                         )
                      ) LIMIT ?"
            ),
            [
                first_app.into(),
                first_app.into(),
                last_app.into(),
                ((limit + 1) as i64).into(),
            ],
        ))
        .await
        .map_err(StorageError::database)?;
    if rows.len() > limit {
        return Err(invalid_record());
    }
    rows.into_iter()
        .map(|row| {
            let entry = StoredAlarm::decode(row)?;
            Ok((entry.alarm.rule_id, entry))
        })
        .collect()
}

async fn insert_alarm(
    db: &DatabaseTransaction,
    alarm: &QuotaAlarm,
    scope: QuotaAlarmScope,
) -> NGResult<bool> {
    let record = serde_json::to_string(alarm).map_err(|_| invalid_record())?;
    let inserted = db
        .execute_raw(statement(
            "INSERT INTO quota_alarm (id,rule_id,active,revision,opened_at_ms,record)
             SELECT ?,?,1,1,?,? WHERE (
                 SELECT count(*) FROM quota_alarm WHERE rule_id IN
                 (SELECT id FROM quota_alarm_rule WHERE resource=? AND app_id=?)
             )<? AND (?=0 OR (SELECT alarms FROM quota_alarm_app_history_budget WHERE id=1)<?)",
            [
                alarm.id.to_string().into(),
                alarm.rule_id.into(),
                alarm.opened_at.timestamp_millis().into(),
                record.into(),
                scope.resource().as_str().into(),
                scope.app_id().unwrap_or(0).into(),
                MAX_ALARMS.into(),
                scope.app_id().unwrap_or(0).into(),
                APP_ARCHIVE_LIMIT.into(),
            ],
        ))
        .await
        .map_err(StorageError::database)?;
    Ok(inserted.rows_affected() == 1)
}

struct RuleObservation {
    evidence: QuotaAlarmEvidence,
    policy_revision: QuotaAmount,
    source: TransitionSource,
}

/// One state machine serves both gateway-wide and application-scoped rules.
async fn observe_rule(
    db: &DatabaseTransaction,
    rule: &QuotaAlarmRule,
    current: Option<StoredAlarm>,
    observation: RuleObservation,
) -> NGResult<(QuotaAlarmNotification, bool)> {
    let RuleObservation {
        evidence,
        policy_revision,
        source,
    } = observation;
    let mut signal = QuotaAlarmNotification {
        rule_id: rule.id,
        metric: rule.metric,
        severity: rule.severity,
        firing: false,
        silenced: false,
    };
    if let Some(mut current) = current {
        let previous = current.alarm.phase;
        if current.alarm.observe(rule, evidence) {
            current.save(db).await?;
            if previous != current.alarm.phase {
                record_transition(
                    db,
                    &current.alarm,
                    Some(previous),
                    evidence,
                    policy_revision,
                    source,
                )
                .await?;
            }
        }
        if current.alarm.phase.is_active() {
            signal.firing = matches!(
                current.alarm.phase,
                QuotaAlarmPhase::Firing | QuotaAlarmPhase::Acknowledged
            );
            signal.silenced = signal.firing
                && current
                    .alarm
                    .silenced_until
                    .is_some_and(|until| until > evidence.sampled_at);
            return Ok((signal, false));
        }
    }
    if let Some(pending) = QuotaAlarm::open(rule, evidence) {
        if !insert_alarm(db, &pending, rule.scope).await? {
            return Ok((signal, true));
        }
        record_transition(db, &pending, None, evidence, policy_revision, source).await?;
    }
    Ok((signal, false))
}

/// Only a phase transition is an audit event. Regular sampling does not grow the history.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct AlarmTransition {
    kind: &'static str,
    previous: Option<QuotaAlarmPhase>,
    phase: QuotaAlarmPhase,
    sampled_at: DateTime<Utc>,
    owner_id: Uuid,
    policy_revision: QuotaAmount,
    owner_uptime_ms: QuotaAmount,
    successful_handoffs: QuotaAmount,
    #[serde(flatten)]
    source: TransitionSource,
}

#[derive(Clone, Copy, Serialize)]
#[serde(untagged, rename_all_fields = "camelCase")]
enum TransitionSource {
    ExtensionStore {
        refusals_total: QuotaAmount,
        desired_mismatch: bool,
        persistence_unsettled: bool,
        external_source_drift: Option<bool>,
    },
    QuotaManagement {
        resource: QuotaAlarmResource,
        refused_source_backing: QuotaAmount,
    },
    NorthwardAppQueue {
        resource: QuotaAlarmResource,
        app_id: i32,
        desired_revision: QuotaAmount,
        refusals_total: QuotaAmount,
        broker_acknowledged: QuotaAmount,
        transport_flushed: QuotaAmount,
        applied_locally: QuotaAmount,
        has_pending_work: bool,
        no_progress_age_ms: Option<QuotaAmount>,
        last_completion_age_ms: Option<QuotaAmount>,
    },
}

async fn record_transition(
    db: &DatabaseTransaction,
    alarm: &QuotaAlarm,
    previous: Option<QuotaAlarmPhase>,
    evidence: QuotaAlarmEvidence,
    policy_revision: QuotaAmount,
    source: TransitionSource,
) -> NGResult<()> {
    append_event(
        db,
        alarm.id,
        evidence.sampled_at,
        &AlarmTransition {
            kind: "observation",
            previous,
            phase: alarm.phase,
            sampled_at: evidence.sampled_at,
            owner_id: evidence.owner_id,
            policy_revision,
            owner_uptime_ms: evidence.owner_uptime_ms,
            successful_handoffs: evidence.successful_handoffs,
            source,
        },
    )
    .await
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct RuleAudit<'a> {
    actor_id: i32,
    previous: &'a QuotaAlarmRule,
    next: &'a QuotaAlarmRule,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct OperatorAudit<'a> {
    kind: &'static str,
    actor_id: i32,
    previous: QuotaAlarmPhase,
    phase: QuotaAlarmPhase,
    acknowledged: bool,
    silenced_until: Option<DateTime<Utc>>,
    reason: &'a str,
}

async fn append_event(
    db: &DatabaseTransaction,
    alarm: Uuid,
    at: DateTime<Utc>,
    event: &impl Serialize,
) -> NGResult<()> {
    let event = serde_json::to_string(event).map_err(|_| invalid_record())?;
    db.execute_raw(statement(
        "INSERT INTO quota_alarm_event (alarm_id,recorded_at_ms,event) VALUES(?,?,?)",
        [
            alarm.to_string().into(),
            at.timestamp_millis().into(),
            event.into(),
        ],
    ))
    .await
    .map_err(StorageError::database)?;
    Ok(())
}

fn signed(value: QuotaAmount) -> NGResult<i64> {
    i64::try_from(value.0).map_err(|_| invalid_record())
}

fn decode_metric(raw: i32) -> NGResult<QuotaAlarmMetric> {
    Ok(match raw {
        1 => QuotaAlarmMetric::PendingOperations,
        2 => QuotaAlarmMetric::ReservedBytes,
        3 => QuotaAlarmMetric::RefusalsPerSecond,
        4 => QuotaAlarmMetric::OwnerProgressAge,
        5 => QuotaAlarmMetric::DesiredPolicyMismatch,
        6 => QuotaAlarmMetric::PersistenceUnsettled,
        7 => QuotaAlarmMetric::ExternalSourceDrift,
        8 => QuotaAlarmMetric::SourceBackingRefusalsPerSecond,
        9 => QuotaAlarmMetric::AppQueueRetentionPressure,
        10 => QuotaAlarmMetric::AppQueueRefusalsPerSecond,
        11 => QuotaAlarmMetric::AppQueueMailboxPressure,
        12 => QuotaAlarmMetric::AppQueueConfigurationMismatch,
        13 => QuotaAlarmMetric::AppQueueOwnerProgressAge,
        _ => return Err(invalid_record()),
    })
}

fn decode_severity(raw: i32) -> NGResult<QuotaAlarmSeverity> {
    Ok(match raw {
        1 => QuotaAlarmSeverity::Warning,
        2 => QuotaAlarmSeverity::Critical,
        _ => return Err(invalid_record()),
    })
}

fn decode_rule(row: QueryResult) -> NGResult<QuotaAlarmRule> {
    let metric = decode_metric(row.try_get("", "metric").map_err(StorageError::database)?)?;
    let severity = decode_severity(
        row.try_get("", "severity")
            .map_err(StorageError::database)?,
    )?;
    let resource = metric.resource();
    let app_id: i32 = row.try_get("", "app_id").map_err(StorageError::database)?;
    let scope = QuotaAlarmScope::new(resource, (app_id != 0).then_some(app_id))
        .map_err(|_| invalid_record())?;
    if row
        .try_get::<String>("", "resource")
        .map_err(StorageError::database)?
        != resource.as_str()
    {
        return Err(invalid_record());
    }
    let rule = QuotaAlarmRule {
        id: row.try_get("", "id").map_err(StorageError::database)?,
        revision: positive(&row, "revision")?,
        scope,
        metric,
        severity,
        threshold_unit: metric.unit(),
        maximum_threshold: metric.maximum_threshold(),
        enabled: row
            .try_get::<i32>("", "enabled")
            .map_err(StorageError::database)?
            == 1,
        high_threshold: row
            .try_get("", "high_threshold")
            .map_err(StorageError::database)?,
        clear_threshold: row
            .try_get("", "clear_threshold")
            .map_err(StorageError::database)?,
        fire_after_ms: positive(&row, "fire_after_ms")?,
        recover_after_ms: positive(&row, "recover_after_ms")?,
    };
    rule.validate().map_err(|_| invalid_record())?;
    Ok(rule)
}

fn positive(row: &QueryResult, name: &str) -> NGResult<QuotaAmount> {
    let value = nonnegative(row, name)?;
    (value > 0)
        .then_some(QuotaAmount(value))
        .ok_or_else(invalid_record)
}

fn nonnegative(row: &QueryResult, name: &str) -> NGResult<u64> {
    u64::try_from(
        row.try_get::<i64>("", name)
            .map_err(StorageError::database)?,
    )
    .map_err(|_| invalid_record())
}

fn statement(sql: &str, arguments: impl IntoIterator<Item = Value>) -> Statement {
    Statement::from_sql_and_values(DatabaseBackend::Sqlite, sql, arguments)
}

fn invalid_record() -> NGError {
    NGError::InvalidStateError("Quota alarm storage returned inconsistent facts".into())
}

struct EditRule {
    scope: QuotaAlarmScope,
    edit: QuotaAlarmRuleEdit,
    actor_id: i32,
    grant: QuotaPublicationGrant,
    _credit: ByteLease,
}
#[async_trait]
impl WriteCommand for EditRule {
    type Output = QuotaAlarmRule;
    type Error = NGError;
    async fn execute(self, db: &DatabaseConnection, commit: WriteCommit) -> NGResult<Self::Output> {
        let Self {
            scope,
            edit,
            actor_id,
            grant,
            _credit,
        } = self;
        let transaction = db.begin().await.map_err(StorageError::database)?;
        let result:NGResult<_>=async{

        if let Some(app_id) = scope.app_id() {
            if transaction
                .query_one_raw(statement("SELECT id FROM app WHERE id=?", [app_id.into()]))
                .await
                .map_err(StorageError::database)?
                .is_none()
            {
                return Err(StorageError::EntityNotFound("Installed application".into()).into());
            }
        }
        let previous = read::rules_in(&transaction, scope)
            .await?
            .into_iter()
            .find(|rule| rule.id == edit.rule_id)
            .ok_or_else(|| StorageError::EntityNotFound("Quota alarm rule".into()))?;
        let next = edit.edit(&previous)?;
        if previous != next {
            grant.check()?;
            let affected = transaction
                .execute_raw(statement(
                    "UPDATE quota_alarm_rule
                     SET revision=?,enabled=?,high_threshold=?,clear_threshold=?,fire_after_ms=?,recover_after_ms=?
                     WHERE id=? AND revision=?",
                    [
                        signed(next.revision)?.into(),
                        i32::from(next.enabled).into(),
                        i64::from(next.high_threshold).into(),
                        i64::from(next.clear_threshold).into(),
                        signed(next.fire_after_ms)?.into(),
                        signed(next.recover_after_ms)?.into(),
                        next.id.into(),
                        signed(previous.revision)?.into(),
                    ],
                ))
                .await.map_err(StorageError::database)?;
            if affected.rows_affected() != 1 {
                return Err(NGError::ConfigurationConflict(
                    "The quota alarm rule was updated concurrently".into(),
                ));
            }
            let event = serde_json::to_string(&RuleAudit {
                actor_id,
                previous: &previous,
                next: &next,
            })
            .map_err(|_| invalid_record())?;
            let logged = transaction
                .execute_raw(statement(
                    "INSERT INTO quota_alarm_rule_event(rule_id,recorded_at_ms,event)
                     SELECT ?,?,? WHERE
                     (SELECT count(*) FROM quota_alarm_rule_event WHERE rule_id=?)<?
                     AND (?=0 OR (SELECT rule_edits FROM quota_alarm_app_history_budget WHERE id=1)<?)",
                    [
                        next.id.into(),
                        Utc::now().timestamp_millis().into(),
                        event.into(),
                        next.id.into(),
                        MAX_RULE_EVENTS.into(),
                        scope.app_id().unwrap_or(0).into(),
                        APP_ARCHIVE_LIMIT.into(),
                    ],
                ))
                .await.map_err(StorageError::database)?;
            if logged.rows_affected() != 1 {
                return Err(NGError::DataAdmission);
            }
        }

        Ok(next)
        }.await;
        commit.conclude(transaction, result).await
    }
}

struct Administer {
    scope: QuotaAlarmScope,
    id: Uuid,
    action: QuotaAlarmAction,
    actor_id: i32,
    grant: QuotaPublicationGrant,
    _credit: ByteLease,
}
#[async_trait]
impl WriteCommand for Administer {
    type Output = QuotaAlarm;
    type Error = NGError;
    async fn execute(self, db: &DatabaseConnection, commit: WriteCommit) -> NGResult<Self::Output> {
        let Self {
            scope,
            id,
            action,
            actor_id,
            grant,
            _credit,
        } = self;
        let now = Utc::now();
        action.validate(now)?;
        let transaction = db.begin().await.map_err(StorageError::database)?;
        let result: NGResult<_> = async {
            let row = transaction
                .query_one_raw(statement(
                    &format!(
                    "SELECT {RECORD_COLUMNS} FROM quota_alarm WHERE id=?
                     AND rule_id IN (SELECT id FROM quota_alarm_rule WHERE resource=? AND app_id=?)"
                ),
                    [
                        id.to_string().into(),
                        scope.resource().as_str().into(),
                        scope.app_id().unwrap_or(0).into(),
                    ],
                ))
                .await
                .map_err(StorageError::database)?
                .ok_or_else(|| StorageError::EntityNotFound("Quota alarm".into()))?;
            let mut current = StoredAlarm::decode(row)?;
            let previous = current.alarm.phase;
            if !matches!(
                previous,
                QuotaAlarmPhase::Firing | QuotaAlarmPhase::Acknowledged
            ) {
                return Err(NGError::ConfigurationConflict(
                    "Only a firing or acknowledged alarm can be changed".into(),
                ));
            }
            let mut acknowledged = false;
            if action.acknowledge && previous == QuotaAlarmPhase::Firing {
                current.alarm.acknowledged_by = Some(actor_id);
                current.alarm.phase = QuotaAlarmPhase::Acknowledged;
                acknowledged = true;
            }
            let silenced = action
                .silence_until
                .filter(|deadline| current.alarm.silenced_until != Some(*deadline));
            if let Some(expiry) = silenced {
                current.alarm.silenced_until = Some(expiry);
            }
            if acknowledged || silenced.is_some() {
                let count = transaction
                    .query_one_raw(statement(
                        "SELECT count(*) AS used FROM quota_alarm_event WHERE alarm_id=?",
                        [id.to_string().into()],
                    ))
                    .await
                    .map_err(StorageError::database)?
                    .ok_or_else(invalid_record)?
                    .try_get::<i64>("", "used")
                    .map_err(StorageError::database)?;
                if count >= OPERATOR_EVENT_BOUND {
                    return Err(NGError::DataAdmission);
                }
                grant.check()?;
                current.alarm.updated_at = current.alarm.updated_at.max(now);
                current.save(&transaction).await?;
                append_event(
                    &transaction,
                    id,
                    now,
                    &OperatorAudit {
                        kind: "operator",
                        actor_id,
                        previous,
                        phase: current.alarm.phase,
                        acknowledged,
                        silenced_until: silenced,
                        reason: action.reason.trim(),
                    },
                )
                .await?;
            }

            Ok(current.alarm)
        }
        .await;
        commit.conclude(transaction, result).await
    }
}

struct Observe {
    sample: ExtensionStoreQuotaSnapshot,
    prior: Option<QuotaAlarmPriorSample>,
    source_policy: Option<ExtensionStoreSettings>,
    management: Option<(QuotaManagementSnapshot, Option<QuotaAlarmPriorSample>)>,
    _credit: ByteLease,
}
#[async_trait]
impl WriteCommand for Observe {
    type Output = AlarmObservation;
    type Error = NGError;
    async fn execute(self, db: &DatabaseConnection, commit: WriteCommit) -> NGResult<Self::Output> {
        let Self {
            sample,
            prior,
            source_policy,
            management,
            _credit,
        } = self;
        let sample = &sample;
        let management = management.as_ref().map(|(sample, prior)| (sample, *prior));
        let transaction = db.begin().await.map_err(StorageError::database)?;
        let result: NGResult<_> = async {
            let rules = SqliteQuotaAlarms::all_rules(&transaction).await?;
            let mut active = active_alarms(&transaction, 0, 0).await?;
            let unresolved = unresolved_in::<ExtensionStoreQuotaPatch>(&transaction).await?;
            let journal = ExtensionStoreAlarmJournalFacts {
                external_source_drift: match (unresolved.is_none(), source_policy) {
                    (true, Some(policy)) => Some(!sample.has_policy(&policy)),
                    _ => None,
                },
                desired_mismatch: unresolved.as_ref().is_some_and(|change| {
                    change.phase == QuotaChangePhase::DesiredCommitted
                        && !sample.has_policy(&change.intent.desired)
                }),
                persistence_unsettled: unresolved.as_ref().is_some_and(|change| {
                    matches!(
                        change.phase,
                        QuotaChangePhase::Prepared | QuotaChangePhase::RecoveryRequired
                    )
                }),
            };
            let management = management.map(|(sample, prior)| {
                (sample, QuotaAlarmEvidence::quota_management(sample, prior))
            });
            let management_current =
                management.is_some_and(|(_, evidence)| evidence.pressure.is_some());
            let extension_context = TransitionSource::ExtensionStore {
                refusals_total: sample.refusals_total,
                desired_mismatch: journal.desired_mismatch,
                persistence_unsettled: journal.persistence_unsettled,
                external_source_drift: journal.external_source_drift,
            };
            let mut extension_history_saturated = false;
            let mut management_history_saturated = false;
            let mut notifications = Vec::with_capacity(RULE_COUNT);
            for rule in rules {
                let (evidence, policy_revision, source, history_saturated, notify) =
                    match rule.scope {
                        QuotaAlarmScope::ExtensionStore => (
                            QuotaAlarmEvidence::extension_store(&rule, sample, prior, journal),
                            sample.policy_revision,
                            extension_context,
                            &mut extension_history_saturated,
                            true,
                        ),
                        QuotaAlarmScope::QuotaManagement => {
                            let Some((sample, evidence)) = management else {
                                continue;
                            };
                            (
                                evidence,
                                sample.ingress.policy_revision,
                                TransitionSource::QuotaManagement {
                                    resource: rule.scope.resource(),
                                    refused_source_backing: sample.refused_source_backing,
                                },
                                &mut management_history_saturated,
                                management_current,
                            )
                        }
                        QuotaAlarmScope::NorthwardAppQueue { .. } => return Err(invalid_record()),
                    };
                let (signal, refused) = observe_rule(
                    &transaction,
                    &rule,
                    active.remove(&rule.id),
                    RuleObservation {
                        evidence,
                        policy_revision,
                        source,
                    },
                )
                .await?;
                *history_saturated |= refused;
                if notify {
                    notifications.push(signal);
                }
            }

            Ok(AlarmObservation {
                extension_history_saturated,
                management_history_saturated,
                management_current,
                notifications,
            })
        }
        .await;
        commit.conclude(transaction, result).await
    }
}
