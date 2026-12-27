//! Explicit execution permissions for one installed target, independent of its data subscription.

use super::{
    authorize, change_one, conflict, execute, required, statement, Record, SqliteCommissioning,
};
use crate::{
    persistence::begin_writer,
    writer::{fingerprint::bounded_json, WriteAdmission, WriteClass, WriteCommand, WriteCommit},
};
use async_trait::async_trait;
use futures_util::TryStreamExt;
use ng_gateway_domain::{
    domain::{
        action::Parameters,
        commissioning::{invalid, valid_text, Authority},
        control::{
            access::{Access, Address, Consumer, SetAccess, Subject},
            feedback::{Binding, Rule, MAX_CONDITIONS},
        },
    },
    error::{engineering::EngineeringError, storage::StorageError, NGError, NGResult},
};
use ng_gateway_models::{control::method::ActionTarget, value::data_type::DataType};
use sea_orm::{ConnectionTrait, DatabaseConnection, DatabaseTransaction, StreamTrait};

/// Scope proof includes the prior account-visible choices and original version.
pub(super) async fn load(tx: &DatabaseTransaction, address: Address) -> NGResult<Access> {
    let Address {
        channel_id,
        device_id,
        subject,
        target_id,
    } = address;
    if channel_id <= 0 || device_id <= 0 || target_id <= 0 {
        return Err(invalid("invalid control exposure address"));
    }
    let query = match subject {
        Subject::Action => {
            "SELECT a.name,h.desired_revision FROM action a JOIN device d ON d.id=a.device_id
            JOIN channel_configuration h ON h.channel_id=d.channel_id
            WHERE d.channel_id=? AND a.device_id=? AND a.id=?"
        }
        Subject::Point => {
            "SELECT p.name,h.desired_revision FROM point p JOIN device d ON d.id=p.device_id
            JOIN channel_configuration h ON h.channel_id=d.channel_id
            WHERE d.channel_id=? AND p.device_id=? AND p.id=? AND p.access_mode IN (1,2)"
        }
    };
    let row = required(
        tx,
        query,
        [channel_id.into(), device_id.into(), target_id.into()],
    )
    .await?;
    let revision = row.field::<i64>("desired_revision")?;
    let name = row.field::<String>("name")?;
    let mut rows=tx.stream_raw(statement(
        "SELECT a.id,a.name,a.desired_revision,EXISTS(SELECT 1 FROM control_exposure g
        WHERE g.device_id=?1 AND g.target_kind=?2 AND g.target_id=?3 AND g.application_id=a.id AND g.app_revision=a.desired_revision) AS granted
        FROM app a WHERE EXISTS(SELECT 1 FROM app_sub s WHERE s.app_id=a.id AND (s.all_devices=1 OR EXISTS
            (SELECT 1 FROM json_each(s.device_ids) dev WHERE dev.value=?1))) ORDER BY a.id LIMIT 1025",
        [device_id.into(),subject.as_str().into(),target_id.into()])).await.map_err(StorageError::database)?;
    let mut applications = Vec::new();
    while let Some(item) = rows.try_next().await.map_err(StorageError::database)? {
        if applications.len() >= 1024 {
            return Err(EngineeringError::Capacity("application permission review").into());
        }
        let record = Record(item);
        applications.push(Consumer {
            id: record.field("id")?,
            name: record.field("name")?,
            revision: record.field("desired_revision")?,
            granted: record.field("granted")?,
        });
    }
    drop(rows);
    let stored = tx
        .query_all_raw(statement(
            "SELECT condition,stale FROM feedback_definition
        WHERE device_id=? AND target_kind=? AND target_id=? ORDER BY point_id LIMIT 9",
            [device_id.into(), subject.as_str().into(), target_id.into()],
        ))
        .await
        .map_err(StorageError::database)?;
    if stored.len() > MAX_CONDITIONS {
        return Err(EngineeringError::Integrity("too many feedback conditions").into());
    }
    let mut feedback = Vec::<Binding>::with_capacity(stored.len());
    let mut feedback_stale = false;
    for item in stored {
        let row = Record(item);
        feedback.push(row.json("condition")?);
        feedback_stale |= row.field::<bool>("stale")?;
    }
    let event = required(
        tx,
        "SELECT coalesce(max(sequence),0) AS last FROM control_exposure_event
        WHERE device_id=? AND target_kind=? AND target_id=?",
        [device_id.into(), subject.as_str().into(), target_id.into()],
    )
    .await?;
    let digest = bounded_json(
        &(
            "control-exposure",
            address,
            revision,
            &name,
            &applications,
            &feedback,
            feedback_stale,
            event.field::<i64>("last")?,
        ),
        524288,
    )?
    .0;
    Ok(Access {
        address,
        revision,
        name,
        applications,
        feedback,
        feedback_stale,
        digest,
    })
}

pub(super) async fn replace(
    store: &SqliteCommissioning,
    access: Authority,
    request: SetAccess,
) -> NGResult<Access> {
    if request.applications.len() > 128
        || request.applications.iter().any(|&id| id <= 0)
        || request.applications.windows(2).any(|w| w[0] >= w[1])
        || !valid_text(&request.reason, 512)
    {
        return Err(invalid(
            "supply a distinct sorted list of applications and a reason",
        ));
    }
    if let Some(rules) = &request.feedback {
        Rule::validate(rules)?;
    }
    let bytes = request
        .feedback
        .as_ref()
        .map_or(0, |rules| rules.len() * 8192 + 65536)
        + request.applications.capacity() * size_of::<i32>()
        + request.reason.capacity()
        + size_of::<Replace>();
    let credit = store.writer.retain_input(bytes)?;
    let admission = WriteAdmission {
        class: WriteClass::Application,
        bytes,
        work: 2312,
        deadline: access.deadline,
    };
    store
        .writer
        .submit(admission, || {
            Ok(Replace {
                access,
                request,
                _credit: credit,
            })
        })
        .await
}

struct Replace {
    access: Authority,
    request: SetAccess,
    _credit: ng_gateway_runtime::admission::ByteLease,
}

#[async_trait]
impl WriteCommand for Replace {
    type Output = Access;
    type Error = NGError;
    async fn execute(self, db: &DatabaseConnection, commit: WriteCommit) -> NGResult<Access> {
        let tx = begin_writer(db).await?;
        let result = self.stage(&tx).await;
        commit.conclude(tx, result).await
    }
}
impl Replace {
    async fn stage(self, tx: &DatabaseTransaction) -> NGResult<Access> {
        authorize(tx, self.access).await?;
        let req = self.request;
        let before = load(tx, req.address).await?;
        if before.digest != req.expected {
            return Err(conflict(
                "application list, target or grants changed since review",
            ));
        }
        let Address {
            device_id,
            subject,
            target_id,
            ..
        } = req.address;
        let kind = subject.as_str();
        let feedback = if let Some(rules) = req.feedback {
            let bindings = resolve(tx, req.address, rules).await?;
            execute(tx,"DELETE FROM feedback_definition WHERE device_id=? AND target_kind=? AND target_id=?",
                [device_id.into(),kind.into(),target_id.into()]).await?;
            for binding in &bindings {
                change_one(tx,"INSERT INTO feedback_definition(device_id,target_kind,target_id,point_id,condition) VALUES(?,?,?,?,?)",
                    [device_id.into(),kind.into(),target_id.into(),binding.point_id.into(),serde_json::to_string(binding)?.into()]).await?;
            }
            bindings
        } else {
            if before.feedback_stale && !req.applications.is_empty() {
                return Err(conflict(
                    "confirm new feedback bindings before enabling external controls",
                ));
            }
            before.feedback
        };
        execute(
            tx,
            "DELETE FROM control_exposure WHERE device_id=? AND target_kind=? AND target_id=?",
            [device_id.into(), kind.into(), target_id.into()],
        )
        .await?;
        for &app in &req.applications {
            let selected = before
                .applications
                .binary_search_by_key(&app, |a| a.id)
                .map_err(|_| invalid("application is not subscribed to the selected device"))?;
            change_one(tx,"INSERT INTO control_exposure(device_id,target_kind,target_id,application_id,app_revision,revision,binding_digest) VALUES (?,?,?,?,?,?,?)",
                [device_id.into(),kind.into(),target_id.into(),app.into(),before.applications[selected].revision.into(),before.revision.into(),before.digest.to_vec().into()]).await?;
        }
        change_one(tx,"INSERT INTO control_exposure_event(device_id,target_kind,target_id,revision,owner,previous_digest,applications,feedback,reason,registered_ms)
            VALUES (?,?,?,?,?,?,?,?,?,?)",[device_id.into(),kind.into(),target_id.into(),before.revision.into(),self.access.session.user_id.into(),
            before.digest.to_vec().into(),serde_json::to_string(&req.applications)?.into(),serde_json::to_string(&feedback)?.into(),req.reason.into(),crate::commissioning::now_ms().into()]).await?;
        authorize(tx, self.access).await?;
        load(tx, req.address).await
    }
}

async fn resolve(
    tx: &DatabaseTransaction,
    address: Address,
    rules: Vec<Rule>,
) -> NGResult<Vec<Binding>> {
    if rules.is_empty() {
        return Ok(Vec::new());
    }
    let Address {
        device_id,
        subject,
        target_id,
        ..
    } = address;
    let value_type = |row: Record| -> NGResult<DataType> {
        DataType::try_from(row.field::<i16>("logical")?)
            .map_err(|_| invalid("unknown feedback data type"))
    };
    let (point_type, action) = match subject {
        Subject::Point => {
            let value=required(tx,"SELECT coalesce(transform_data_type,data_type) AS logical FROM point WHERE id=? AND device_id=? AND access_mode IN (1,2)",
                [target_id.into(),device_id.into()]).await?;
            (Some(value_type(value)?), None)
        }
        Subject::Action => {
            let row = required(
                tx,
                "SELECT target,inputs FROM action WHERE id=? AND device_id=?
                AND length(CAST(target AS BLOB))+length(CAST(inputs AS BLOB))<=262144",
                [target_id.into(), device_id.into()],
            )
            .await?;
            (
                None,
                Some((
                    row.json::<ActionTarget>("target")?,
                    row.json::<Parameters>("inputs")?,
                )),
            )
        }
    };
    let mut bindings = Vec::with_capacity(rules.len());
    for rule in rules {
        let row = required(
            tx,
            "SELECT id,coalesce(transform_data_type,data_type) AS logical FROM point
            WHERE device_id=? AND key=? AND access_mode IN (0,2)",
            [device_id.into(), rule.point_key.as_str().into()],
        )
        .await?;
        let input = point_type.or_else(|| {
            action
                .as_ref()
                .and_then(|(target, inputs)| rule.expected.action_input(target, &inputs.0))
        });
        let binding = Binding {
            point_id: row.field("id")?,
            data_type: value_type(row)?,
            rule,
        };
        binding.check(subject, input)?;
        bindings.push(binding);
    }
    Ok(bindings)
}
