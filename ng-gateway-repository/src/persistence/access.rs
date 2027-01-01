//! Control dependencies in deterministic primary-key order. Every page and
//! admission retry is evaluated within the caller's original read snapshot.
use super::read_page;
use ng_gateway_domain::error::{storage::StorageError, NGResult};
use sea_orm::{DatabaseBackend, DatabaseTransaction, QueryResult, Statement};

pub(crate) enum Dependencies {
    Effective(i64),
    Exposure,
    Feedback,
}

/// If a page ends partway through a device, finish the local primary-key
/// suffix before walking subsequent devices. SQLite cannot seek this suffix
/// through a tuple that also includes the joined device key.
enum Cursor {
    Following(i32),
    Within {
        device: i32,
        kind: String,
        target: i32,
        member: i32,
    },
}

impl Dependencies {
    pub(crate) async fn visit(
        self,
        tx: &DatabaseTransaction,
        channel: i32,
        mut process: impl FnMut(QueryResult) -> NGResult<()>,
    ) -> NGResult<()> {
        let (fields, source, member) = match self {
            Self::Effective(_) => (
                "e.application_id,e.app_revision",
                "control_exposure e ON e.device_id=d.id
                 CROSS JOIN app a ON a.id=e.application_id AND a.desired_revision=e.app_revision
                 WHERE d.channel_id=? AND d.status=0 AND e.revision<=?",
                "application_id",
            ),
            Self::Exposure => (
                "e.application_id,e.app_revision,e.revision,e.binding_digest",
                "control_exposure e ON e.device_id=d.id WHERE d.channel_id=?",
                "application_id",
            ),
            Self::Feedback => (
                "e.point_id,e.condition,e.stale",
                "feedback_definition e ON e.device_id=d.id WHERE d.channel_id=?",
                "point_id",
            ),
        };
        // This installed index orders by (channel_id, rowid). Require it even
        // under stale statistics so unrelated channels cannot extend a writer turn.
        let projection = format!(
            "SELECT e.device_id,e.target_kind,e.target_id,{fields}
             FROM device d INDEXED BY idx_device_channel_id CROSS JOIN {source}"
        );
        let following = format!(
            "{projection} AND d.id>? ORDER BY d.id,e.target_kind,e.target_id,e.{member} LIMIT ?"
        );
        let within = format!(
            "{projection} AND d.id=? AND e.device_id=?
             AND (e.target_kind,e.target_id,e.{member})>(?,?,?)
             ORDER BY e.target_kind,e.target_id,e.{member} LIMIT ?"
        );
        let mut cursor = Cursor::Following(0);
        let mut maximum = 256i64;
        loop {
            let rows = read_page(tx, &mut maximum, |limit| {
                let device = match cursor {
                    Cursor::Following(id) | Cursor::Within { device: id, .. } => id,
                };
                let mut values = Vec::with_capacity(8);
                values.push(channel.into());
                if let Self::Effective(revision) = self {
                    values.push(revision.into());
                }
                values.push(device.into());
                let sql = match &cursor {
                    Cursor::Following(_) => &following,
                    Cursor::Within {
                        kind,
                        target,
                        member,
                        ..
                    } => {
                        values.push(device.into());
                        values.push(kind.as_str().into());
                        values.push((*target).into());
                        values.push((*member).into());
                        &within
                    }
                };
                values.push(limit.into());
                Statement::from_sql_and_values(DatabaseBackend::Sqlite, sql.as_str(), values)
            })
            .await
            .map_err(StorageError::database)?;
            let next = if let Some(row) = rows.last().filter(|_| rows.len() == maximum as usize) {
                Some(Cursor::Within {
                    device: row.try_get_by_index(0).map_err(StorageError::database)?,
                    kind: row.try_get_by_index(1).map_err(StorageError::database)?,
                    target: row.try_get_by_index(2).map_err(StorageError::database)?,
                    member: row.try_get_by_index(3).map_err(StorageError::database)?,
                })
            } else {
                match cursor {
                    Cursor::Within { device, .. } => Some(Cursor::Following(device)),
                    Cursor::Following(_) => None,
                }
            };
            for row in rows {
                process(row)?;
            }
            let Some(next) = next else { return Ok(()) };
            cursor = next;
        }
    }
}
