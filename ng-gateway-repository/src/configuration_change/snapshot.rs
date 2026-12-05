//! The same ordered projection feeds native validation and its in-transaction proof.

use super::ChannelTopology;
use crate::{
    persistence::{
        action::Model as ActionModel,
        channel::{Entity, Model as ChannelModel},
        device::Model,
        point::Model as PointModel,
    },
    writer::fingerprint::Transcript,
};
use ng_gateway_domain::error::{storage::StorageError, NGError, NGResult};
use sea_orm::{
    sqlx::{self, sqlite::SqliteResultLimitError},
    ConnectionTrait, DatabaseBackend, DbErr, EntityTrait, FromQueryResult, RuntimeErr, Statement,
};
use sqlx::Error as SqlxError;

const PAGE_ROWS: i64 = 64;
const DEVICES: &str = "SELECT * FROM device WHERE channel_id=?1 AND id>?3 ORDER BY id LIMIT ?4";

// Split the active device and all subsequent devices. Both sides seek directly
// to an indexed (parent, rowid) instead of rescanning prior children on every page.
macro_rules! children {
    ($table:literal) => {
        concat!("SELECT p.*,d.id AS scan_device,p.id AS scan_member FROM device d JOIN ", $table,
            " p ON p.device_id=d.id WHERE d.channel_id=?1 AND d.id=?2 AND p.id>?3 UNION ALL ",
            "SELECT p.*,d.id AS scan_device,p.id AS scan_member FROM device d JOIN ", $table,
            " p ON p.device_id=d.id WHERE d.channel_id=?1 AND d.id>?2 ORDER BY scan_device,scan_member LIMIT ?4")
    };
}

fn smaller_page(cause: &DbErr) -> bool {
    let DbErr::Query(RuntimeErr::SqlxError(driver)) = cause else {
        return false;
    };
    let SqlxError::Decode(cause) = driver.as_ref() else {
        return false;
    };
    matches!(
        cause.downcast_ref::<SqliteResultLimitError>(),
        Some(
            SqliteResultLimitError::Rows { .. }
                | SqliteResultLimitError::Bytes { .. }
                | SqliteResultLimitError::RetainedData { .. }
        )
    )
}

async fn visit_rows<R: FromQueryResult>(
    db: &impl ConnectionTrait,
    channel: i32,
    sql: &'static str,
    position: impl Fn(&R) -> (i64, i64),
    mut visit: impl FnMut(R) -> NGResult<()>,
) -> NGResult<()> {
    let mut cursor = (i64::MIN, i64::MIN);
    let mut maximum = PAGE_ROWS;
    loop {
        let page = db
            .query_all_raw(Statement::from_sql_and_values(
                DatabaseBackend::Sqlite,
                sql,
                [
                    channel.into(),
                    cursor.0.into(),
                    cursor.1.into(),
                    maximum.into(),
                ],
            ))
            .await;
        let rows = match page {
            Ok(rows) => rows,
            Err(cause) if maximum > 1 && smaller_page(&cause) => {
                maximum /= 2;
                continue;
            }
            Err(cause) => return Err(StorageError::database(cause).into()),
        };
        let complete = rows.len() < maximum as usize;
        for row in rows {
            let value = R::from_query_result(&row, "").map_err(StorageError::database)?;
            cursor = position(&value);
            visit(value)?;
        }
        if complete {
            return Ok(());
        }
    }
}

enum Member {
    Device(Model),
    Point(PointModel),
    Action(ActionModel),
}

async fn visit_members(
    db: &impl ConnectionTrait,
    id: i32,
    mut visit: impl FnMut(Member) -> NGResult<()>,
) -> NGResult<()> {
    visit_rows(
        db,
        id,
        DEVICES,
        |d: &Model| (0, i64::from(d.id)),
        |d| visit(Member::Device(d)),
    )
    .await?;
    visit_rows(
        db,
        id,
        children!("point"),
        |p: &PointModel| (i64::from(p.device_id), i64::from(p.id)),
        |p| visit(Member::Point(p)),
    )
    .await?;
    visit_rows(
        db,
        id,
        children!("action"),
        |a: &ActionModel| (i64::from(a.device_id), i64::from(a.id)),
        |a| visit(Member::Action(a)),
    )
    .await
}

impl ChannelTopology {
    pub(super) async fn load(db: &impl ConnectionTrait, id: i32) -> NGResult<Self> {
        let channel = Self::channel(db, id).await?;
        let mut snapshot = Self {
            channel,
            devices: Vec::new(),
        };
        let mut point_parent = 0;
        let mut action_parent = 0;
        visit_members(db, id, |row| {
            match row {
                Member::Device(row) => snapshot.devices.push((row, Vec::new(), Vec::new())),
                Member::Point(row) => {
                    while snapshot
                        .devices
                        .get(point_parent)
                        .is_some_and(|d| d.0.id < row.device_id)
                    {
                        point_parent += 1;
                    }
                    let parent = snapshot
                        .devices
                        .get_mut(point_parent)
                        .filter(|d| d.0.id == row.device_id)
                        .ok_or_else(|| {
                            NGError::InvalidStateError("point escaped its channel snapshot".into())
                        })?;
                    parent.1.push(row);
                }
                Member::Action(row) => {
                    while snapshot
                        .devices
                        .get(action_parent)
                        .is_some_and(|d| d.0.id < row.device_id)
                    {
                        action_parent += 1;
                    }
                    let parent = snapshot
                        .devices
                        .get_mut(action_parent)
                        .filter(|d| d.0.id == row.device_id)
                        .ok_or_else(|| {
                            NGError::InvalidStateError("action escaped its channel snapshot".into())
                        })?;
                    parent.2.push(row);
                }
            }
            Ok(())
        })
        .await?;
        Ok(snapshot)
    }

    pub(crate) async fn channel(db: &impl ConnectionTrait, id: i32) -> NGResult<ChannelModel> {
        Entity::find_by_id(id)
            .one(db)
            .await
            .map_err(StorageError::database)?
            .ok_or_else(|| StorageError::EntityNotFound(format!("channel {id}")).into())
    }

    /// Hash each bounded page inside the owning transaction and retain no second topology.
    pub(crate) async fn stored_fingerprint(
        db: &impl ConnectionTrait,
        id: i32,
        maximum: usize,
    ) -> NGResult<[u8; 32]> {
        let mut proof = Transcript::new(maximum);
        proof.row(0, &Self::channel(db, id).await?)?;
        visit_members(db, id, |row| match row {
            Member::Device(row) => proof.row(1, &row),
            Member::Point(row) => proof.row(2, &row),
            Member::Action(row) => proof.row(3, &row),
        })
        .await?;
        Ok(proof.finish().0)
    }

    pub(crate) fn fingerprint(&self, maximum: usize) -> NGResult<([u8; 32], usize, usize)> {
        let mut proof = Transcript::new(maximum);
        proof.row(0, &self.channel)?;
        for (device, _, _) in &self.devices {
            proof.row(1, device)?;
        }
        for (_, points, _) in &self.devices {
            for point in points {
                proof.row(2, point)?;
            }
        }
        for (_, _, actions) in &self.devices {
            for action in actions {
                proof.row(3, action)?;
            }
        }
        Ok(proof.finish())
    }
}
