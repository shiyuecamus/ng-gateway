//! Received authority/route reads for management GETs and the original writer validator.
//!
//! Production writers and readers share the same complete native decoding semantics.
//! Native arguments own independent original-domain credit until reset/completion;
//! complete decoded results transfer their temporary receipt only once.

use sqlx::Error as SqlxError;
pub(super) mod decode;

use super::ControlAuthorityRepository;
use crate::control_operation::{native::AuditArguments, ControlError};
use decode::Receiving;
use futures_util::StreamExt;
#[cfg(test)]
use ng_gateway_domain::domain::control::ControlAuthorityEvent;
use ng_gateway_domain::domain::control::{ControlAuthority, ControlRouteBinding};
use ng_gateway_models::{control::binding::PhysicalAuthorityId, identity::DeviceId};
#[cfg(test)]
use ng_gateway_runtime::allocation::Buffer;
use ng_gateway_runtime::{
    admission::{ByteLease, DataLease},
    allocation::{BackingOwner, Shared},
};
use sea_orm::{
    sqlx::{self, sqlite::SqliteArguments, Arguments, Either, Executor, Sqlite},
    ConnAcquireErr, DatabaseConnection, DatabaseConnectionType, DatabaseTransaction, DbErr,
    QueryResult, RuntimeErr,
};
use std::mem::size_of;

// Original query_one returns at most one row. LIMIT1 retains that cap while the
// actual native stream reaches EOF before the pooled connection is released.
const AUTHORITY: &str = "SELECT * FROM control_authority WHERE authority_id=? LIMIT 1";
const ROUTE: &str = "SELECT * FROM control_authority_route_binding WHERE device_id=? LIMIT 1";

impl ControlAuthorityRepository {
    /// Receive the complete authority on the caller's original locked writer.
    pub(super) async fn read_authority_transaction(
        transaction: &DatabaseTransaction,
        id: PhysicalAuthorityId,
        receiving: &Shared<DataLease>,
    ) -> Result<Option<BackingOwner<ControlAuthority, ByteLease>>, ControlError> {
        let mut output = ByteLease::new(receiving.budget().clone());
        let mut arguments = AuditArguments::new(receiving)?;
        arguments.display(format_args!("{id}"))?;
        let Some(row) = arguments
            .one(
                transaction,
                "SELECT * FROM control_authority WHERE authority_id=?",
            )
            .await?
        else {
            return Ok(None);
        };
        let value = Receiving::new(&mut output, receiving).authority(&row)?;
        drop(row);
        Ok(Some(BackingOwner::new(value, output)))
    }

    /// Preserve the full original route decoder and its own temporary result responsibility.
    pub(super) async fn read_route_transaction(
        transaction: &DatabaseTransaction,
        device_id: DeviceId,
        receiving: &Shared<DataLease>,
    ) -> Result<Option<BackingOwner<ControlRouteBinding, ByteLease>>, ControlError> {
        let mut output = ByteLease::new(receiving.budget().clone());
        let mut arguments = AuditArguments::new(receiving)?;
        arguments.int(device_id.into())?;
        let Some(row) = arguments
            .one(
                transaction,
                "SELECT * FROM control_authority_route_binding WHERE device_id=?",
            )
            .await?
        else {
            return Ok(None);
        };
        let value = Receiving::new(&mut output, receiving).route(&row)?;
        drop(row);
        Ok(Some(BackingOwner::new(value, output)))
    }

    /// Read original append-order history while complete event backing stays independently owned.
    #[cfg(test)]
    pub(super) async fn read_events(
        db: &DatabaseConnection,
        id: PhysicalAuthorityId,
        receiving: &Shared<DataLease>,
    ) -> Result<BackingOwner<Buffer<ControlAuthorityEvent>, ByteLease>, ControlError> {
        let mut output = ByteLease::new(receiving.budget().clone());
        let mut args = ReadArguments::new(receiving)?;
        args.authority(id)?;
        let rows = args
            .all(
                db,
                "SELECT * FROM control_authority_event WHERE authority_id=? ORDER BY id",
                receiving,
            )
            .await?;
        let mut events = Buffer::default();
        for row in rows.iter() {
            let event = Receiving::new(&mut output, receiving).event(row)?;
            if events.len() == events.capacity() {
                let capacity = events
                    .capacity()
                    .checked_mul(2)
                    .map(|n| n.max(4))
                    .ok_or(ControlError::ReceivingCapacity)?;
                events
                    .try_grow_capacity(receiving.budget(), capacity)
                    .map_err(|_| ControlError::ReceivingCapacity)?;
            }
            events
                .try_push_with(|| event)
                .map_err(|_| ControlError::ReceivingCapacity)?;
        }
        Ok(BackingOwner::new(events, output))
    }

    /// Preserve presence-only occupancy semantics without decoding its ignored stored UUID.
    #[cfg(test)]
    pub(super) async fn has_unresolved(
        db: &DatabaseConnection,
        id: PhysicalAuthorityId,
        receiving: &Shared<DataLease>,
    ) -> Result<bool, ControlError> {
        let mut args = ReadArguments::new(receiving)?;
        args.authority(id)?;
        Ok(args
            .one(
                db,
                "SELECT operation_id FROM control_operation_occupancy WHERE authority_id=? LIMIT 1",
                receiving,
            )
            .await?
            .is_some())
    }

    /// Keep the original distinct-driver aggregate and positive-counter validation order.
    pub(super) async fn requires_whole_authority(
        db: &DatabaseConnection,
        id: PhysicalAuthorityId,
        receiving: &Shared<DataLease>,
    ) -> Result<bool, ControlError> {
        let mut args = ReadArguments::new(receiving)?;
        args.authority(id)?;
        let row=args.one(db,"SELECT COUNT(DISTINCT c.driver_id) AS driver_count FROM control_authority_route_binding r JOIN channel c ON c.id=r.channel_id WHERE r.authority_id=?",receiving).await?.ok_or_else(||super::invalid("physical authority route query returned no aggregate"))?;
        Ok(super::nonnegative(row.try_get("", "driver_count")?)? > 1)
    }

    /// Read all six authority fields, retaining result backing in `receiving`.
    /// The caller must keep this original receipt through the final data consumer.
    pub(crate) async fn read_authority(
        db: &DatabaseConnection,
        id: PhysicalAuthorityId,
        receiving: &Shared<DataLease>,
    ) -> Result<Option<BackingOwner<ControlAuthority, ByteLease>>, ControlError> {
        let mut output = ByteLease::new(receiving.budget().clone());
        let mut arguments = ReadArguments::new(receiving)?;
        arguments.authority(id)?;
        let Some(row) = arguments.one(db, AUTHORITY, receiving).await? else {
            return Ok(None);
        };
        let value = Receiving::new(&mut output, receiving).authority(&row)?;
        drop(row);
        Ok(Some(BackingOwner::new(value, output)))
    }

    /// Read the complete route in the original field/error order.
    /// `device_id` is decoded before `channel_id`; absence remains `Ok(None)`.
    pub(crate) async fn read_route(
        db: &DatabaseConnection,
        device_id: DeviceId,
        receiving: &Shared<DataLease>,
    ) -> Result<Option<BackingOwner<ControlRouteBinding, ByteLease>>, ControlError> {
        let mut output = ByteLease::new(receiving.budget().clone());
        let mut arguments = ReadArguments::new(receiving)?;
        arguments.device(device_id.into())?;
        let Some(row) = arguments.one(db, ROUTE, receiving).await? else {
            return Ok(None);
        };
        let value = Receiving::new(&mut output, receiving).route(&row)?;
        drop(row);
        Ok(Some(BackingOwner::new(value, output)))
    }
}

/// Single-key native arguments retain their own receipt before the first bind.
struct ReadArguments {
    values: SqliteArguments,
    owner: Shared<DataLease>,
}

impl ReadArguments {
    /// Use the original data budget without keeping temporary argument credit in the result.
    fn new(receiving: &Shared<DataLease>) -> Result<Self, ControlError> {
        let original = receiving.budget();
        let owner = Shared::try_new(original, || {
            DataLease::from(ByteLease::new(original.clone()))
        })
        .map_err(|_| ControlError::ReceivingCapacity)?;
        let mut values = SqliteArguments::default();
        values
            .retain_data(&owner)
            .map_err(|_| ControlError::ReceivingCapacity)?;
        Ok(Self { values, owner })
    }

    /// Format the same UUID only after exact text admission.
    fn authority(&mut self, id: PhysicalAuthorityId) -> Result<(), ControlError> {
        let text = self
            .owner
            .format(format_args!("{id}"))
            .map_err(|_| ControlError::ReceivingCapacity)?;
        self.values
            .add(text)
            .map_err(SqlxError::Encode)
            .map_err(query)
    }

    /// Retain SQLite's original i32 parameter data independently from output backing.
    fn device(&mut self, id: i32) -> Result<(), ControlError> {
        self.owner
            .grow(size_of::<i32>())
            .map_err(|_| ControlError::ReceivingCapacity)?;
        self.values
            .add(id)
            .map_err(SqlxError::Encode)
            .map_err(query)
    }

    /// Drain one real SQL statement before releasing its pool connection and decoding fields.
    async fn one(
        self,
        db: &DatabaseConnection,
        sql: &'static str,
        receiving: &Shared<DataLease>,
    ) -> Result<Option<QueryResult>, ControlError> {
        if matches!(&db.inner, DatabaseConnectionType::Disconnected) {
            return Err(DbErr::Conn(RuntimeErr::Internal(
                receiving
                    .format(format_args!("Disconnected"))
                    .map_err(|_| ControlError::ReceivingCapacity)?,
            ))
            .into());
        }
        if !matches!(
            &db.inner,
            DatabaseConnectionType::SqlxSqlitePoolConnection(_)
        ) {
            return Err(DbErr::BackendNotSupported {
                db: "non-SQLx SQLite",
                ctx: "control authority read",
            }
            .into());
        }
        let mut connection = db
            .get_sqlite_connection_pool()
            .acquire()
            .await
            .map_err(acquire)?;
        let Self { values, owner } = self;
        let mut row = None;
        let mut first_error = None;
        let mut completions = 0usize;
        {
            let mut stream =
                (&mut *connection).fetch_many(sqlx::query_with::<Sqlite, _>(sql, values));
            while let Some(item) = stream.next().await {
                match item {
                    Ok(Either::Right(value)) if row.is_none() && first_error.is_none() => {
                        row = Some(QueryResult::from(value))
                    }
                    Ok(Either::Right(_)) => {}
                    Ok(Either::Left(_)) => completions = completions.saturating_add(1),
                    Err(error) if first_error.is_none() => first_error = Some(query(error)),
                    Err(_) => {}
                }
            }
        }
        drop(connection);
        drop(owner);
        if let Some(error) = first_error {
            return Err(error);
        }
        if completions != 1 {
            return Err(DbErr::Query(RuntimeErr::Internal(
                receiving
                    .format(format_args!(
                        "control authority query did not produce exactly one native completion"
                    ))
                    .map_err(|_| ControlError::ReceivingCapacity)?,
            ))
            .into());
        }
        Ok(row)
    }
    /// Admit actual all-row array growth and drain the pooled query through its native EOF.
    #[cfg(test)]
    async fn all(
        self,
        db: &DatabaseConnection,
        sql: &'static str,
        receiving: &Shared<DataLease>,
    ) -> Result<Buffer<QueryResult>, ControlError> {
        if matches!(&db.inner, DatabaseConnectionType::Disconnected) {
            return Err(DbErr::Conn(RuntimeErr::Internal(
                receiving
                    .format(format_args!("Disconnected"))
                    .map_err(|_| ControlError::ReceivingCapacity)?,
            ))
            .into());
        }
        if !matches!(
            &db.inner,
            DatabaseConnectionType::SqlxSqlitePoolConnection(_)
        ) {
            return Err(DbErr::BackendNotSupported {
                db: "non-SQLx SQLite",
                ctx: "control authority read",
            }
            .into());
        }
        let mut connection = db
            .get_sqlite_connection_pool()
            .acquire()
            .await
            .map_err(acquire)?;
        let Self { values, owner } = self;
        let mut rows = Buffer::default();
        let mut first_error = None;
        let mut completions = 0usize;
        {
            let mut stream =
                (&mut *connection).fetch_many(sqlx::query_with::<Sqlite, _>(sql, values));
            while let Some(item) = stream.next().await {
                match item {
                    Ok(Either::Right(value)) if first_error.is_none() => {
                        if rows.len() == rows.capacity() {
                            let capacity = rows.capacity().checked_mul(2).map(|n| n.max(4));
                            if capacity.is_none_or(|n| {
                                rows.try_grow_capacity(receiving.budget(), n).is_err()
                            }) {
                                first_error = Some(ControlError::ReceivingCapacity);
                            }
                        }
                        if first_error.is_none()
                            && rows.try_push_with(|| QueryResult::from(value)).is_err()
                        {
                            first_error = Some(ControlError::ReceivingCapacity);
                        }
                    }
                    Ok(Either::Right(_)) => {}
                    Ok(Either::Left(_)) => completions = completions.saturating_add(1),
                    Err(error) if first_error.is_none() => first_error = Some(query(error)),
                    Err(_) => {}
                }
            }
        }
        drop(connection);
        drop(owner);
        if let Some(error) = first_error {
            return Err(error);
        }
        if completions != 1 {
            return Err(DbErr::Query(RuntimeErr::Internal(
                receiving
                    .format(format_args!(
                        "control authority query did not produce exactly one native completion"
                    ))
                    .map_err(|_| ControlError::ReceivingCapacity)?,
            ))
            .into());
        }
        Ok(rows)
    }
}

/// Preserve original native query errors without manufacturing an unadmitted copy.
fn query(error: SqlxError) -> ControlError {
    DbErr::Query(RuntimeErr::SqlxError(error.into())).into()
}

/// Preserve the original acquire categories before any row-field decoding.
fn acquire(error: SqlxError) -> ControlError {
    match error {
        SqlxError::PoolTimedOut => DbErr::ConnectionAcquire(ConnAcquireErr::Timeout),
        SqlxError::PoolClosed => DbErr::ConnectionAcquire(ConnAcquireErr::ConnectionClosed),
        other => DbErr::Conn(RuntimeErr::SqlxError(other.into())),
    }
    .into()
}

#[cfg(test)]
#[path = "../../../tests/unit/control_authority/read/database.rs"]
pub(super) mod fixture;
#[cfg(test)]
#[path = "../../../tests/unit/control_authority/read/native.rs"]
mod native_tests;
#[cfg(test)]
#[path = "../../../tests/unit/control_authority/read.rs"]
mod tests;

#[cfg(test)]
#[path = "../../../tests/unit/control_authority/read/transaction.rs"]
mod transaction_tests;

#[cfg(test)]
#[path = "../../../tests/unit/control_authority/read/event.rs"]
mod event_tests;
