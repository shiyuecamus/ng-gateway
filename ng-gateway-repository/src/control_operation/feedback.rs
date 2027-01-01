//! Feedback is registered before the effective grant and retained separately from protocol completion.

use super::{
    begin_write, invalid, statement, ControlError, SqliteControlOperations, WriteAdmission,
    WriteClass, WriteCommand, WriteCommit,
};
use crate::writer::{PreparedWrite, SqliteWriter};
use chrono::Utc;
use ng_gateway_domain::{
    domain::control::{
        feedback::{
            Baseline, Binding, Evidence, Expected, Rule, Verdict, MAX_CONDITIONS, MAX_ORIGINAL,
        },
        ControlOperation,
    },
    json_bound,
};
use ng_gateway_models::{
    control::phase::ControlSendPhase,
    identity::{ChannelId, DeviceId, OperationId, PointId},
    value::NGValue,
};
use ng_gateway_runtime::{
    admission::{ByteLease, DataLease},
    allocation::{BackingOwner, Shared},
};
use sea_orm::{ConnectionTrait, DatabaseConnection, DatabaseTransaction};
use serde::{de::value::StrDeserializer, Deserialize};
use serde_json::{
    value::{self, RawValue},
    Error as JsonError,
};
use std::{
    collections::BTreeSet,
    slice,
    sync::{Arc, Mutex, OnceLock},
};

/// One business decision from the same transaction as the physical grant.
/// The original condition text is retained separately by SQLite.
#[derive(Debug)]
pub struct Decision {
    /// Operation to which the rule and expected value belong.
    pub operation: OperationId,
    /// Resolved topology owner, checked again before arming the observation.
    pub channel: ChannelId,
    /// Actual installed device, independent of the display label.
    pub device: DeviceId,
    /// Validated predicate as registered.
    pub binding: Binding,
    /// Computed once from the immutable target and the registered predicate.
    pub expected: NGValue,
}

impl Decision {
    /// The original JSON string retires at insertion. The watch holds only
    /// the checked rule and its logical value, including variable backing.
    fn retained_heap(&self) -> Option<usize> {
        let rule = &self.binding.rule;
        let rule_bytes = match &rule.expected {
            Expected::Written => 0,
            Expected::Argument { key } => key.capacity(),
            Expected::Constant { value } => {
                json_bound::owned_value_bound(value, MAX_ORIGINAL).ok()?.0
            }
        };
        rule.point_key
            .capacity()
            .checked_add(rule_bytes)?
            .checked_add(self.expected.retained_heap_bytes()?)
    }
}

pub(super) struct Conditions {
    rows: Vec<(PointId, String)>,
    decisions: Vec<Decision>,
    lease: ByteLease,
}

impl Conditions {
    /// Match the immutable resolved coordinate, including after a device has been renamed.
    pub(super) async fn resolve(
        tx: &DatabaseTransaction,
        operation: &ControlOperation,
        receiving: &DataLease,
    ) -> Result<Self, ControlError> {
        let mut lease = ByteLease::new(receiving.budget().clone());
        let mut rows = Vec::new();
        let target = &operation.target_snapshot.resolution.target;
        let (kind, id) = target.object().coordinate();
        let requested = tx
            .query_all_raw(statement(
                "SELECT point_id,condition,stale FROM feedback_definition
            WHERE device_id=? AND target_kind=? AND target_id=? ORDER BY point_id LIMIT 9",
                vec![
                    i32::from(operation.device_id).into(),
                    kind.as_str().into(),
                    id.into(),
                ],
            ))
            .await?;
        if requested.len() > MAX_CONDITIONS {
            return Err(invalid("too many feedback predicates"));
        }
        if !requested.is_empty() && !lease.grow(16_384 + requested.len() * 8192) {
            return Err(ControlError::ReceivingCapacity);
        }
        let mut decisions = Vec::new();
        decisions
            .try_reserve_exact(requested.len())
            .map_err(|_| ControlError::ReceivingCapacity)?;
        rows.try_reserve_exact(requested.len())
            .map_err(|_| ControlError::ReceivingCapacity)?;
        for row in requested {
            if row.try_get::<bool>("", "stale")? {
                return Err(invalid(
                    "configured feedback binding has changed and requires confirmation",
                ));
            }
            let point_id = PointId::try_from(row.try_get::<i32>("", "point_id")?)
                .map_err(|_| invalid("invalid feedback point"))?;
            let original = row.try_get::<String>("", "condition")?;
            let binding: Binding = serde_json::from_str(&original)?;
            Rule::validate(slice::from_ref(&binding.rule))
                .map_err(|_| invalid("malformed feedback rule"))?;
            if binding.point_id != point_id {
                return Err(invalid(
                    "feedback value cannot be resolved for this operation",
                ));
            }
            let expected = binding
                .expected(target)
                .map_err(|_| invalid("feedback value cannot be resolved for this operation"))?;
            decisions.push(Decision {
                operation: operation.operation_id,
                channel: operation.target_snapshot.resolution.channel_id,
                device: operation.target_snapshot.resolution.device_id,
                binding,
                expected,
            });
            rows.push((point_id, original));
        }
        Ok(Self {
            rows,
            decisions,
            lease,
        })
    }

    /// Reserve both bounded originals up front. No feedback row can consume completion credits.
    pub(super) fn retained(&self) -> u64 {
        self.rows
            .iter()
            .map(|(_, text)| (text.len() + 2 * MAX_ORIGINAL + 256) as u64)
            .sum()
    }

    pub(super) async fn register(
        mut self,
        tx: &DatabaseTransaction,
        id: OperationId,
    ) -> Result<Option<Shared<[Decision]>>, ControlError> {
        for (point, condition) in self.rows {
            tx.execute_raw(statement("INSERT INTO operation_feedback(operation_id,point_id,condition,verdict) VALUES(?,?,?,'waiting')",
                vec![id.to_string().into(),i32::from(point).into(),condition.into()])).await?;
        }
        if self.decisions.is_empty() {
            return Ok(None);
        }
        let bytes = self
            .decisions
            .iter()
            .try_fold(
                self.decisions
                    .capacity()
                    .checked_mul(size_of::<Decision>())
                    .ok_or(ControlError::ReceivingCapacity)?,
                |bytes, decision| bytes.checked_add(decision.retained_heap()?),
            )
            .ok_or(ControlError::ReceivingCapacity)?;
        if !self.lease.shrink_to(bytes) {
            return Err(ControlError::ReceivingCapacity);
        }
        let budget = self.lease.budget().clone();
        let retained = Shared::try_new(&budget, || BackingOwner::new(self.decisions, self.lease))
            .map_err(|_| ControlError::ReceivingCapacity)?;
        Ok(Some(retained.map(|decisions| decisions.as_slice())))
    }
}

/// A pending point is exclusive even when two different commands can affect it.
pub(super) async fn enroll(
    tx: &DatabaseTransaction,
    id: OperationId,
    phase: ControlSendPhase,
    baselines: Vec<Baseline>,
) -> Result<(), ControlError> {
    if !matches!(
        phase,
        ControlSendPhase::Action | ControlSendPhase::ParameterWrite | ControlSendPhase::Operate
    ) {
        return if baselines.is_empty() {
            Ok(())
        } else {
            Err(invalid("feedback cannot begin on select or cancel"))
        };
    }
    if baselines.len() > MAX_CONDITIONS {
        return Err(invalid("too many feedback baselines"));
    }
    let now = Utc::now().timestamp_millis();
    for baseline in baselines {
        if baseline.original.get().len() > MAX_ORIGINAL
            || baseline.deadline_ms <= now
            || baseline.deadline_ms > now + 300_000
        {
            return Err(invalid("feedback baseline has expired or exceeds capacity"));
        }
        let changed=tx.execute_raw(statement("UPDATE operation_feedback SET baseline=?,deadline_ms=?,verdict='pending'
            WHERE operation_id=? AND point_id=? AND verdict='waiting' AND NOT EXISTS
             (SELECT 1 FROM operation_feedback active WHERE active.point_id=? AND active.verdict='pending')",
            vec![baseline.original.get().into(),baseline.deadline_ms.into(),id.to_string().into(),
                i32::from(baseline.point_id).into(),i32::from(baseline.point_id).into()])).await?;
        if changed.rows_affected() != 1 {
            return Err(invalid(
                "feedback point is busy or baseline binding is stale",
            ));
        }
    }
    if tx
        .query_one_raw(statement(
            "SELECT 1 FROM operation_feedback WHERE operation_id=? AND verdict IN ('waiting','not_sent') LIMIT 1",
            vec![id.to_string().into()],
        ))
        .await?
        .is_some()
    {
        return Err(invalid("a feedback baseline is missing for this control"));
    }
    Ok(())
}

impl SqliteControlOperations {
    /// Bind a single writer reservation to the original activation and baseline.
    /// Holding this capability never checks out a connection or queues a wait.
    pub fn reserve_feedback(
        &self,
        id: OperationId,
        baseline: &Baseline,
    ) -> Result<FeedbackCompletion, ControlError> {
        if baseline.original.get().len() > MAX_ORIGINAL {
            return Err(invalid("invalid feedback baseline reservation"));
        }
        let input = baseline.original.get().len()
            + MAX_ORIGINAL
            + size_of::<Record>()
            + 4 * size_of::<usize>()
            + OBSERVER_BYTES;
        let credit = self.writer.retain_input(input)?;
        let claim = Claim {
            id,
            point: baseline.point_id,
            deadline_ms: baseline.deadline_ms,
            baseline: Arc::from(baseline.original.get()),
        };
        if !self
            .observers
            .0
            .lock()
            .map_err(|_| ControlError::ReceivingCapacity)?
            .insert(claim.clone())
        {
            return Err(invalid(
                "a completion owner already holds this feedback baseline",
            ));
        }
        let record = Arc::new(Record {
            claim,
            observers: Arc::clone(&self.observers),
            report: OnceLock::new(),
            _credit: credit,
        });
        let reserved = self
            .writer
            .reserve_completion(input, 2, || Ok(Finish(Arc::clone(&record))))?;
        Ok(FeedbackCompletion {
            record,
            writer: Arc::clone(&self.writer),
            reserved: Some(reserved),
        })
    }
}

/// One reservation carries its original bytes through SQL, retry and recovery.
/// A replay is permitted only for the exact same immutable terminal observation.
pub struct FeedbackCompletion {
    record: Arc<Record>,
    writer: Arc<SqliteWriter>,
    reserved: Option<PreparedWrite<(), ControlError>>,
}

/// The final record reference owns the live-table entry through handoff,
/// retries and SQL completion. A separate baseline is a separate witness.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Claim {
    id: OperationId,
    point: PointId,
    deadline_ms: i64,
    baseline: Arc<str>,
}

const OBSERVER_BYTES: usize = 16 * (size_of::<Claim>() + size_of::<usize>());

#[derive(Default)]
pub(super) struct Observers(Mutex<BTreeSet<Claim>>);

struct Record {
    claim: Claim,
    observers: Arc<Observers>,
    report: OnceLock<(Verdict, Box<RawValue>)>,
    _credit: ByteLease,
}

impl Drop for Record {
    fn drop(&mut self) {
        self.observers
            .0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(&self.claim);
    }
}

impl FeedbackCompletion {
    /// Seal the original evidence before releasing the live observation owner.
    pub fn record(&self, verdict: Verdict, observation: Box<RawValue>) -> Result<(), ControlError> {
        if observation.get().len() > MAX_ORIGINAL
            || matches!(
                verdict,
                Verdict::Waiting | Verdict::Pending | Verdict::NotSent
            )
        {
            return Err(invalid("invalid feedback completion"));
        }
        self.record
            .report
            .set((verdict, observation))
            .map_err(|_| invalid("feedback already sealed"))
    }

    /// Reuse the reserved job for the first attempt. Later attempts compare
    /// the exact original row and never issue a protocol operation.
    pub async fn persist(&mut self) -> Result<(), ControlError> {
        if self.record.report.get().is_none() {
            self.record(
                Verdict::Uncertain,
                value::to_raw_value(&"feedback_owner_lost")?,
            )?;
        }
        if let Some(job) = self.reserved.take() {
            return job.enqueue().await;
        }
        let admission = WriteAdmission {
            class: WriteClass::Completion,
            bytes: self.record._credit.bytes(),
            work: 2,
            deadline: None,
        };
        self.writer
            .submit(admission, || Ok(Finish(Arc::clone(&self.record))))
            .await
    }
}

struct Finish(Arc<Record>);

#[async_trait::async_trait]
impl WriteCommand for Finish {
    type Output = ();
    type Error = ControlError;

    async fn execute(
        self,
        db: &DatabaseConnection,
        commit: WriteCommit,
    ) -> Result<(), ControlError> {
        let record = &self.0;
        let (verdict, observation) = record
            .report
            .get()
            .ok_or_else(|| invalid("feedback has no disposition"))?;
        let tx = begin_write(db).await?;
        let result=async{
            // The immutable baseline includes the activation generation and
            // original slot key. Never match a different operation by point alone.
            let changed=tx.execute_raw(statement(
                "UPDATE operation_feedback SET observation=?,verdict=?
                 WHERE operation_id=? AND point_id=? AND deadline_ms=? AND baseline=? AND verdict='pending'",
                vec![observation.get().into(),verdict.as_str().into(),record.claim.id.to_string().into(),
                    i32::from(record.claim.point).into(),record.claim.deadline_ms.into(),record.claim.baseline.as_ref().into()])).await?;
            if changed.rows_affected()==1 {return Ok(());}
            // Completion priority can overtake a queued grant if its caller was lost.
            // Permanently close an unarmed condition so a later grant cannot orphan it.
            if *verdict == Verdict::Uncertain {
                let closed = tx.execute_raw(statement(
                    "UPDATE operation_feedback SET verdict='not_sent' WHERE operation_id=? AND point_id=? AND verdict='waiting'",
                    vec![record.claim.id.to_string().into(), i32::from(record.claim.point).into()]
                )).await?;
                if closed.rows_affected()==1 {return Ok(());}
            }
            let same=tx.query_one_raw(statement(
                "SELECT 1 FROM operation_feedback WHERE operation_id=? AND point_id=?
                 AND ((verdict='not_sent' AND ?='uncertain') OR (deadline_ms=? AND baseline=? AND verdict=? AND observation=?))",
                vec![record.claim.id.to_string().into(),i32::from(record.claim.point).into(),verdict.as_str().into(),record.claim.deadline_ms.into(),
                     record.claim.baseline.as_ref().into(),verdict.as_str().into(),observation.get().into()])).await?;
            if same.is_none(){return Err(invalid("feedback completion conflicts with history"));}
            Ok(())
        }.await;
        commit.conclude(tx, result).await
    }
}

/// A keyset round visits each pending point at most once. A concurrent
/// lower-numbered grant is visited in the next round.
#[derive(Default)]
pub struct PendingCursor {
    after: i32,
}

impl SqliteControlOperations {
    /// Reconcile only rows whose exact pre-grant observer has gone away.
    /// Reading active rows neither borrows the writer nor advances its witness.
    pub async fn recover_feedback_page(
        &self,
        cursor: &mut PendingCursor,
    ) -> Result<usize, ControlError> {
        let limit = self.writer.recovery_batch().max(1);
        let bytes = limit
            .checked_mul(MAX_ORIGINAL * 3 + OBSERVER_BYTES)
            .ok_or(ControlError::ReceivingCapacity)?;
        let credit = self.writer.retain_input(bytes)?;
        let rows = self
            .db
            .query_all_raw(statement(
                "SELECT operation_id,point_id,deadline_ms,baseline FROM operation_feedback
             WHERE verdict='pending' AND point_id>? ORDER BY point_id LIMIT ?",
                vec![cursor.after.into(), super::integer(limit as u64)?.into()],
            ))
            .await?;
        let mut missing = Vec::new();
        let mut last = 0;
        let more = rows.len() == limit;
        for row in rows {
            let point = PointId::try_from(row.try_get::<i32>("", "point_id")?)
                .map_err(|_| invalid("invalid feedback point"))?;
            let claim = Claim {
                id: super::uuid(&row.try_get::<String>("", "operation_id")?)?,
                point,
                deadline_ms: row.try_get("", "deadline_ms")?,
                baseline: Arc::from(row.try_get::<String>("", "baseline")?),
            };
            if !self
                .observers
                .0
                .lock()
                .map_err(|_| ControlError::ReceivingCapacity)?
                .contains(&claim)
            {
                missing.push(claim);
            }
            last = point.into();
        }
        let count = if missing.is_empty() {
            0
        } else {
            let admission = WriteAdmission {
                class: WriteClass::Maintenance,
                bytes,
                work: missing.len() + 1,
                deadline: None,
            };
            self.writer
                .submit(admission, || {
                    Ok(RecoverPage {
                        missing,
                        observers: Arc::clone(&self.observers),
                        _credit: credit,
                    })
                })
                .await?
        };
        cursor.after = if more { last } else { 0 };
        Ok(count)
    }
}

struct RecoverPage {
    missing: Vec<Claim>,
    observers: Arc<Observers>,
    _credit: ByteLease,
}

#[async_trait::async_trait]
impl WriteCommand for RecoverPage {
    type Output = usize;
    type Error = ControlError;

    async fn execute(
        self,
        db: &DatabaseConnection,
        commit: WriteCommit,
    ) -> Result<usize, ControlError> {
        let tx = begin_write(db).await?;
        let result = async {
            let mut settled = 0;
            for claim in self.missing {
                if self.observers.0.lock().map_err(|_| ControlError::ReceivingCapacity)?
                    .contains(&claim) {
                    continue;
                }
                // An absent witness proves uncertainty, even when wall time is
                // past the stored deadline. Never clear physical occupancy here.
                let result = tx.execute_raw(statement(
                    "UPDATE operation_feedback SET verdict='uncertain',observation=json_object('reason','feedback_owner_lost')
                     WHERE operation_id=? AND point_id=? AND deadline_ms=? AND baseline=? AND verdict='pending'",
                    vec![claim.id.to_string().into(), i32::from(claim.point).into(), claim.deadline_ms.into(),
                        claim.baseline.as_ref().into()])).await?;
                settled += usize::from(result.rows_affected() == 1);
            }
            Ok(settled)
        }.await;
        commit.conclude(tx, result).await
    }
}

/// Only operator detail reads this column set. Hot operation polling does not.
pub(super) async fn evidence(
    tx: &DatabaseTransaction,
    id: OperationId,
    receiving: &Shared<DataLease>,
) -> Result<Vec<Evidence>, ControlError> {
    let rows = tx
        .query_all_raw(statement(
            "SELECT * FROM operation_feedback WHERE operation_id=? ORDER BY point_id LIMIT 9",
            vec![id.to_string().into()],
        ))
        .await?;
    if rows.len() > MAX_CONDITIONS {
        return Err(invalid("feedback history overflow"));
    }
    receiving
        .grow(rows.len() * (2 * MAX_ORIGINAL + 4096 + size_of::<Evidence>() + 64))
        .map_err(|_| ControlError::ReceivingCapacity)?;
    rows.into_iter()
        .map(|row| {
            Ok(Evidence {
                point_id: PointId::try_from(row.try_get::<i32>("", "point_id")?)
                    .map_err(|_| invalid("invalid feedback point"))?,
                condition: RawValue::from_string(row.try_get("", "condition")?)?,
                baseline: row
                    .try_get::<Option<String>>("", "baseline")?
                    .map(RawValue::from_string)
                    .transpose()?,
                deadline_ms: row
                    .try_get::<Option<i64>>("", "deadline_ms")?
                    .map(|t| t.to_string()),
                verdict: Verdict::deserialize(StrDeserializer::<JsonError>::new(
                    &row.try_get::<String>("", "verdict")?,
                ))?,
                observation: row
                    .try_get::<Option<String>>("", "observation")?
                    .map(RawValue::from_string)
                    .transpose()?,
            })
        })
        .collect()
}
