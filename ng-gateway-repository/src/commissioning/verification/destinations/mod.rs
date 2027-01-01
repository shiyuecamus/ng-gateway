//! Freeze the published route generation separately from a caller's point filter.
//! Explicit rechecks may name newly installed local subscribers. Their effective
//! membership is proved again inside the window-opening transaction.
use super::{conflict, DatabaseTransaction, EngineeringError, NGResult, Scope, StorageError};
use crate::writer::fingerprint::Transcript;
use futures_util::TryStreamExt;
use ng_gateway_domain::domain::commissioning::publication::DependencyDigest;
use ng_gateway_models::identity::{AppId, AppRevision};
use sea_orm::{raw_sql, FromQueryResult, StreamTrait};
use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Destination {
    pub id: AppId,
    pub revision: AppRevision,
}

impl TryFrom<(i32, i64)> for Destination {
    type Error = EngineeringError;
    fn try_from((id, revision): (i32, i64)) -> Result<Self, Self::Error> {
        Ok(Self {
            id: id
                .try_into()
                .map_err(|_| EngineeringError::Integrity("invalid destination"))?,
            revision: revision
                .try_into()
                .map_err(|_| EngineeringError::Integrity("invalid destination revision"))?,
        })
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Frozen {
    pub points: Vec<i32>,
    pub applications: Vec<Destination>,
}

impl Frozen {
    pub(super) fn decode(scope: &str) -> NGResult<(Scope, Vec<Destination>)> {
        let snapshot: Self = serde_json::from_str(scope).map_err(StorageError::database)?;
        let filter = Scope {
            points: snapshot.points,
            applications: snapshot
                .applications
                .iter()
                .map(|app| i32::from(app.id))
                .collect(),
        };
        filter
            .validate_population()
            .map_err(|_| EngineeringError::Integrity("invalid frozen verification scope"))?;
        Ok((filter, snapshot.applications))
    }
}

#[derive(FromQueryResult, Serialize)]
struct Subscription {
    app_id: i32,
    revision: i64,
    subscription: i32,
    priority: i16,
    all_devices: bool,
    device_ids: Option<String>,
}

pub(super) struct Requested {
    selection: String,
    proof: DependencyDigest,
    cost: usize,
}

struct Set {
    targets: Vec<(i32, i64)>,
    proof: DependencyDigest,
    cost: usize,
}

impl Requested {
    pub(super) async fn prepare(
        tx: &DatabaseTransaction,
        channel: i32,
        ids: &[i32],
    ) -> NGResult<(Self, Vec<(i32, i64)>)> {
        let selection = serde_json::to_string(ids)?;
        let Set {
            targets,
            proof,
            cost,
        } = Self::resolve(tx, channel, &selection).await?;
        if !ids.iter().copied().eq(targets.iter().map(|(id, _)| *id)) {
            return Err(conflict(
                "requested destination is not an active subscriber of this channel",
            ));
        }
        Ok((
            Self {
                selection,
                proof,
                cost,
            },
            targets,
        ))
    }

    async fn resolve(tx: &DatabaseTransaction, channel: i32, selection: &str) -> NGResult<Set> {
        let sql = raw_sql!(
            Sqlite,
            r#"
            SELECT a.id AS app_id, a.desired_revision AS revision, s.id AS subscription,
                   s.priority, s.all_devices, s.device_ids
              FROM json_each({selection}) AS asked
             CROSS JOIN app AS a ON a.id=asked.value
              JOIN app_sub AS s ON s.app_id=a.id
             WHERE a.desired_revision=a.applied_revision AND a.status=0 AND a.configuration_state='active'
               AND (s.all_devices=1 OR EXISTS(
                    SELECT 1 FROM json_each(s.device_ids) AS x
                    JOIN device AS d ON d.id=x.value WHERE d.channel_id={channel}
               ))
             ORDER BY a.id,s.id LIMIT 4097
        "#
        );
        let mut stream = tx.stream_raw(sql).await.map_err(StorageError::database)?;
        let mut trace = Transcript::new(1024 * 1024);
        let mut targets = Vec::new();
        let mut seen = 0;
        while let Some(record) = stream.try_next().await.map_err(StorageError::database)? {
            seen += 1;
            if seen > 4096 {
                return Err(EngineeringError::Capacity("verification subscription rows").into());
            }
            let row =
                Subscription::from_query_result(&record, "").map_err(StorageError::database)?;
            trace.row(1, &row)?;
            let key = (row.app_id, row.revision);
            if targets.last() != Some(&key) {
                targets.push(key);
            }
        }
        let (digest, bytes, rows) = trace.finish();
        Ok(Set {
            targets,
            proof: DependencyDigest(digest),
            cost: rows.max(bytes.div_ceil(1024)),
        })
    }

    pub(super) fn work(&self) -> usize {
        self.cost
    }
    pub(super) fn bytes(&self) -> usize {
        self.selection.capacity()
    }

    pub(super) async fn recheck(&self, tx: &DatabaseTransaction, channel: i32) -> NGResult<()> {
        if Self::resolve(tx, channel, &self.selection).await?.proof != self.proof {
            return Err(conflict(
                "subscriber revision or membership changed before verification",
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod membership;
