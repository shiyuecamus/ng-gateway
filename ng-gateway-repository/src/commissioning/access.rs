//! Explicit execution permissions for one installed target, independent of its data subscription.

use super::{
    authorize, change_one, conflict, execute, required, statement, Record, SqliteCommissioning,
};
use crate::{
    commissioning,
    persistence::{
        begin_writer,
        topology::{Batch, ValuesPage},
    },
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
use ng_gateway_models::{
    control::method::ActionTarget,
    identity::{ConfigurationRevision, PointId},
    value::data_type::DataType,
};
use ng_gateway_runtime::admission::ByteLease;
use sea_orm::{ConnectionTrait, DatabaseConnection, DatabaseTransaction, StreamTrait, Value};

#[derive(Clone, Copy)]
pub(super) struct GrantTarget {
    pub(super) device: i32,
    pub(super) role: &'static str,
    pub(super) id: i32,
}

/// Both commissioning and single-target review install the same bounded
/// relations. Callers own deletion semantics and authorization in their transaction.
#[derive(Default)]
pub(super) struct GrantRows {
    pub(super) feedback: Vec<(GrantTarget, PointId, String)>,
    pub(super) applications: Vec<(GrantTarget, i32, i64)>,
}

impl GrantRows {
    /// Verify each application's reviewed revision in the same statement as its grant.
    pub(super) async fn install(
        self,
        batch: &Batch<'_>,
        revision: i64,
        digest: &[u8; 32],
    ) -> NGResult<()> {
        if !self.feedback.is_empty() {
            let mut page = ValuesPage::new(batch, 5, 0)?;
            let mut row = Vec::with_capacity(5);
            let sql="INSERT INTO feedback_definition(device_id,target_kind,target_id,point_id,condition) VALUES ";
            for (target, source, condition) in self.feedback {
                row.extend([
                    Value::from(target.device),
                    target.role.into(),
                    target.id.into(),
                    i32::from(source).into(),
                    condition.into(),
                ]);
                if !page.can_append(&row)? {
                    page.execute("feedback_definition", sql, "").await?;
                }
                page.append(&mut row);
            }
            page.execute("feedback_definition", sql, "").await?;
        }
        if !self.applications.is_empty() {
            let mut page = ValuesPage::new(batch, 7, 0)?;
            let mut row = Vec::with_capacity(7);
            let prefix =
                "WITH approved(device,kind,target,app_id,expected,revision,binding) AS (VALUES ";
            let suffix =
                ") INSERT INTO control_exposure(device_id,target_kind,target_id,application_id,
                     app_revision,revision,binding_digest)
                     SELECT b.device,b.kind,b.target,a.id,a.desired_revision,b.revision,b.binding
                     FROM approved b JOIN app a ON a.id=b.app_id AND a.desired_revision=b.expected";
            for (target, app, expected) in self.applications {
                row.extend([
                    Value::from(target.device),
                    target.role.into(),
                    target.id.into(),
                    app.into(),
                    expected.into(),
                    revision.into(),
                    digest.to_vec().into(),
                ]);
                if !page.can_append(&row)? {
                    page.execute("control_exposure", prefix, suffix).await?;
                }
                page.append(&mut row);
            }
            page.execute("control_exposure", prefix, suffix).await?;
        }
        Ok(())
    }
}

/// Scope proof includes the prior account-visible choices and original version.
pub(super) async fn load(tx: &DatabaseTransaction, address: Address) -> NGResult<Access> {
    let channel_id = i32::from(address.channel_id);
    let device_id = i32::from(address.device_id);
    let (subject, target_id) = address.target.coordinate();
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
    let revision = ConfigurationRevision::try_from(row.field::<i64>("desired_revision")?)
        .map_err(|_| invalid("invalid control grant revision"))?;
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
            id: record.field::<i32>("id")?.try_into()?,
            name: record.field("name")?,
            revision: record.field::<i64>("desired_revision")?.try_into()?,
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
    if request.applications.len() > SetAccess::MAX_APPLICATIONS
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
    // The row being prepared can coexist with a full binding page. Each
    // target kind is a separately owned SQL string in the statement.
    let rows = request
        .applications
        .len()
        .max(request.feedback.as_ref().map_or(0, Vec::len));
    let page = if rows == 0 {
        0
    } else {
        let (subject, _) = request.address.target.coordinate();
        (rows + 1) * (7 * size_of::<Value>() + subject.as_str().len())
    };
    let bytes = request
        .feedback
        .as_ref()
        .map_or(0, |rules| rules.len() * 8192 + 65536)
        + request.applications.capacity() * size_of::<i32>()
        + request.applications.len()
            * (size_of::<(GrantTarget, i32, i64)>() + request.expected.len())
        + page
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
                credit,
            })
        })
        .await
}

struct Replace {
    access: Authority,
    request: SetAccess,
    credit: ByteLease,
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
        let device_id = i32::from(req.address.device_id);
        let (subject, target_id) = req.address.target.coordinate();
        let kind = subject.as_str();
        let target = GrantTarget {
            device: device_id,
            role: kind,
            id: target_id,
        };
        let mut inserts = GrantRows::default();
        inserts
            .applications
            .try_reserve_exact(req.applications.len())
            .map_err(|_| NGError::DataAdmission)?;
        for &app in &req.applications {
            let selected = before
                .applications
                .binary_search_by_key(&app, |a| a.id)
                .map_err(|_| invalid("application is not subscribed to the selected device"))?;
            inserts.applications.push((
                target,
                i32::from(app),
                i64::from(before.applications[selected].revision),
            ));
        }
        let feedback = if let Some(rules) = req.feedback {
            let bindings = resolve(tx, req.address, rules).await?;
            execute(tx,"DELETE FROM feedback_definition WHERE device_id=? AND target_kind=? AND target_id=?",
                [device_id.into(),kind.into(),target_id.into()]).await?;
            inserts
                .feedback
                .try_reserve_exact(bindings.len())
                .map_err(|_| NGError::DataAdmission)?;
            for binding in &bindings {
                inserts
                    .feedback
                    .push((target, binding.point_id, serde_json::to_string(binding)?));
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
        let rows = inserts.feedback.len().max(inserts.applications.len());
        if rows != 0 {
            let batch = Batch::new(tx, self.credit.bytes(), rows).await?;
            inserts
                .install(&batch, i64::from(before.revision), &before.digest)
                .await?;
        }
        change_one(tx,"INSERT INTO control_exposure_event(device_id,target_kind,target_id,revision,owner,previous_digest,applications,feedback,reason,registered_ms)
            VALUES (?,?,?,?,?,?,?,?,?,?)",[device_id.into(),kind.into(),target_id.into(),i64::from(before.revision).into(),self.access.session.user_id.into(),
            before.digest.to_vec().into(),serde_json::to_string(&req.applications)?.into(),serde_json::to_string(&feedback)?.into(),req.reason.into(),commissioning::now_ms().into()]).await?;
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
    let device_id = i32::from(address.device_id);
    let (subject, target_id) = address.target.coordinate();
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
    // json_each exposes the original array ordinal. Drive the per-device
    // key index from at most MAX_CONDITIONS inputs, without scanning unrelated points.
    let keys = rules
        .iter()
        .map(|rule| rule.point_key.as_str())
        .collect::<Vec<_>>();
    let rows = tx
        .query_all_raw(statement(
            "SELECT requested.key AS ordinal, p.key AS point_key, p.id,
                coalesce(p.transform_data_type,p.data_type) AS logical
         FROM json_each(?) AS requested CROSS JOIN point AS p
         WHERE p.device_id=? AND p.key=requested.value AND p.access_mode IN (0,2)
         ORDER BY requested.key",
            [serde_json::to_string(&keys)?.into(), device_id.into()],
        ))
        .await
        .map_err(StorageError::database)?;
    if rows.len() != rules.len() {
        return Err(EngineeringError::NotFound("commissioning record").into());
    }
    let mut bindings = Vec::with_capacity(rules.len());
    for (ordinal, (rule, raw)) in rules.into_iter().zip(rows).enumerate() {
        let row = Record(raw);
        if row.field::<i64>("ordinal")? != ordinal as i64
            || row.field::<String>("point_key")? != rule.point_key
        {
            return Err(invalid("feedback binding differs from the reviewed key"));
        }
        let input = point_type.or_else(|| {
            action
                .as_ref()
                .and_then(|(target, inputs)| rule.expected.action_input(target, &inputs.0))
        });
        let binding = Binding {
            point_id: row.field::<i32>("id")?.try_into()?,
            data_type: value_type(row)?,
            rule,
        };
        binding.check(subject, input)?;
        bindings.push(binding);
    }
    Ok(bindings)
}
