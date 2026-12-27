//! Feedback is registered before the effective grant and retained separately from protocol completion.

use super::{
    begin_write, invalid, statement, ControlError, SqliteControlOperations, WriteAdmission,
    WriteClass, WriteCommand, WriteCommit,
};
use chrono::Utc;
use ng_gateway_domain::domain::control::{
    feedback::{Baseline, Binding, Evidence, Rule, Verdict, MAX_CONDITIONS, MAX_ORIGINAL},
    ControlOperation,
};
use ng_gateway_models::control::phase::ControlSendPhase;
use ng_gateway_runtime::{
    admission::{ByteLease, DataLease},
    allocation::Shared,
};
use sea_orm::{ConnectionTrait, DatabaseConnection, DatabaseTransaction};
use serde::Deserialize;
use serde_json::value::RawValue;
use uuid::Uuid;

pub(super) struct Conditions {
    rows: Vec<(i32, String)>,
    _lease: ByteLease,
}

impl Conditions {
    /// The protocol target may be absent on historical synthetic registrations, but cannot
    /// contribute a different point or an inferred action. No query is performed for them.
    pub(super) async fn resolve(
        tx: &DatabaseTransaction,
        operation: &ControlOperation,
        receiving: &DataLease,
    ) -> Result<Self, ControlError> {
        let mut lease = ByteLease::new(receiving.budget().clone());
        let mut rows = Vec::new();
        let target = &operation.target_snapshot;
        let (kind, id) = match (target.get("pointId"), target.get("actionId")) {
            (Some(value), None) => ("point", value),
            (None, Some(value)) => ("action", value),
            (None, None) => {
                return Ok(Self {
                    rows,
                    _lease: lease,
                })
            }
            (Some(_), Some(_)) => return Err(invalid("ambiguous controlled object")),
        };
        let id = id
            .as_i64()
            .filter(|id| *id > 0)
            .ok_or_else(|| invalid("invalid controlled object"))?;
        let requested = tx
            .query_all_raw(statement(
                "SELECT point_id,condition,stale FROM feedback_definition
            WHERE device_id=? AND target_kind=? AND target_id=? ORDER BY point_id LIMIT 9",
                vec![operation.device_id.into(), kind.into(), id.into()],
            ))
            .await?;
        if requested.len() > MAX_CONDITIONS {
            return Err(invalid("too many feedback predicates"));
        }
        if !requested.is_empty() && !lease.grow(16_384 + requested.len() * 8192) {
            return Err(ControlError::ReceivingCapacity);
        }
        for row in requested {
            if row.try_get::<bool>("", "stale")? {
                return Err(invalid(
                    "configured feedback binding has changed and requires confirmation",
                ));
            }
            let point_id = row.try_get::<i32>("", "point_id")?;
            let original = row.try_get::<String>("", "condition")?;
            let binding: Binding = serde_json::from_str(&original)?;
            Rule::validate(std::slice::from_ref(&binding.rule))
                .map_err(|_| invalid("malformed feedback rule"))?;
            if binding.point_id != point_id || binding.expected(target).is_err() {
                return Err(invalid(
                    "feedback value cannot be resolved for this operation",
                ));
            }
            rows.push((point_id, original));
        }
        Ok(Self {
            rows,
            _lease: lease,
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
        self,
        tx: &DatabaseTransaction,
        id: Uuid,
    ) -> Result<(), ControlError> {
        for (point, condition) in self.rows {
            tx.execute_raw(statement("INSERT INTO operation_feedback(operation_id,point_id,condition,verdict) VALUES(?,?,?,'waiting')",
                vec![id.to_string().into(),point.into(),condition.into()])).await?;
        }
        Ok(())
    }
}

/// A pending point is exclusive even when two different commands can affect it.
pub(super) async fn enroll(
    tx: &DatabaseTransaction,
    id: Uuid,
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
                baseline.point_id.into(),baseline.point_id.into()])).await?;
        if changed.rows_affected() != 1 {
            return Err(invalid(
                "feedback point is busy or baseline binding is stale",
            ));
        }
    }
    if tx
        .query_one_raw(statement(
            "SELECT 1 FROM operation_feedback WHERE operation_id=? AND verdict='waiting' LIMIT 1",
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
    /// Read the original predicates, before launching a separate passive observer.
    pub async fn feedback_plan(
        &self,
        id: Uuid,
        receiving: &DataLease,
    ) -> Result<Vec<Binding>, ControlError> {
        let rows=self.db.query_all_raw(statement("SELECT condition FROM operation_feedback WHERE operation_id=? AND verdict='waiting'
            ORDER BY point_id LIMIT 9",vec![id.to_string().into()])).await?;
        if rows.len() > MAX_CONDITIONS {
            return Err(invalid("feedback predicate overflow"));
        }
        receiving
            .grow(rows.len() * 12288)
            .map_err(|_| ControlError::ReceivingCapacity)?;
        rows.into_iter()
            .map(|row| {
                Ok(serde_json::from_str(
                    &row.try_get::<String>("", "condition")?,
                )?)
            })
            .collect()
    }

    /// Only the terminal disposition can change. A retry must be byte-identical.
    pub async fn conclude_feedback(
        &self,
        id: Uuid,
        point: i32,
        verdict: Verdict,
        observation: Box<RawValue>,
    ) -> Result<(), ControlError> {
        let bytes = observation.get().len();
        if bytes > MAX_ORIGINAL
            || matches!(
                verdict,
                Verdict::Waiting | Verdict::Pending | Verdict::NotSent
            )
        {
            return Err(invalid("invalid feedback completion"));
        }
        let admission = WriteAdmission {
            class: WriteClass::Application,
            bytes,
            work: 2,
            deadline: None,
        };
        let credit = self.writer.retain_input(bytes)?;
        self.writer
            .submit(admission, || {
                Ok(Finish {
                    id,
                    point,
                    verdict,
                    observation,
                    _credit: credit,
                })
            })
            .await
    }
}

struct Finish {
    id: Uuid,
    point: i32,
    verdict: Verdict,
    observation: Box<RawValue>,
    _credit: ByteLease,
}

#[async_trait::async_trait]
impl WriteCommand for Finish {
    type Output = ();
    type Error = ControlError;

    async fn execute(
        self,
        db: &DatabaseConnection,
        commit: WriteCommit,
    ) -> Result<(), ControlError> {
        let tx = begin_write(db).await?;
        let result=async{
            let changed=tx.execute_raw(statement("UPDATE operation_feedback SET observation=?,verdict=? WHERE operation_id=? AND point_id=? AND verdict='pending'",
                vec![self.observation.get().into(),self.verdict.as_str().into(),self.id.to_string().into(),self.point.into()])).await?;
            if changed.rows_affected()==1{return Ok(());}
            if tx.query_one_raw(statement("SELECT 1 FROM operation_feedback WHERE operation_id=? AND point_id=? AND verdict=? AND observation=?",
                vec![self.id.to_string().into(),self.point.into(),self.verdict.as_str().into(),self.observation.get().into()])).await?.is_none(){
                return Err(invalid("feedback completion conflicts with history"));
            }
            Ok(())
        }.await;
        commit.conclude(tx, result).await
    }
}

/// Only operator detail reads this column set. Hot operation polling does not.
pub(super) async fn evidence(
    tx: &DatabaseTransaction,
    id: Uuid,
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
                point_id: row.try_get("", "point_id")?,
                condition: RawValue::from_string(row.try_get("", "condition")?)?,
                baseline: row
                    .try_get::<Option<String>>("", "baseline")?
                    .map(RawValue::from_string)
                    .transpose()?,
                deadline_ms: row
                    .try_get::<Option<i64>>("", "deadline_ms")?
                    .map(|t| t.to_string()),
                verdict: Verdict::deserialize(serde::de::value::StrDeserializer::<
                    serde_json::Error,
                >::new(
                    &row.try_get::<String>("", "verdict")?
                ))?,
                observation: row
                    .try_get::<Option<String>>("", "observation")?
                    .map(RawValue::from_string)
                    .transpose()?,
            })
        })
        .collect()
}
