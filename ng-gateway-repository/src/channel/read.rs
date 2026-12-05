//! Channel read snapshots; database rows never escape through the Web API.

use crate::persistence::{
    configuration_state::ConfigurationState,
    integer_enum::{CollectionType, ReportType, Status},
    read_snapshot::ReadSnapshot,
};
use async_trait::async_trait;
use ng_gateway_domain::{
    domain::{
        channel::ChannelPageQuery,
        common::{SortOrder, SortParams},
    },
    error::{storage::StorageError, NGError},
    ports::{
        channel_read::{
            ChannelFields, ChannelRowView, ChannelRows, ConfigurationFields, PublicationFields,
        },
        topology::{TopologyJsonDecoder, TopologyJsonError, TopologyPageBounds, TopologyReadError},
    },
};
use ng_gateway_models::query::PageWindowError;
use ng_gateway_runtime::{
    admission::{ByteBudget, ByteLease, DataLease},
    allocation::{Buffer, Shared},
};
use ng_gateway_sdk::southward::model::ConnectionPolicy;
use sea_orm::{
    sqlx::{
        self,
        sqlite::{SqliteArguments, SqliteRow},
        Arguments, Row, Sqlite, Type, ValueRef,
    },
    ConnAcquireErr, DatabaseConnection, DatabaseConnectionType, DbErr, QueryResult, RuntimeErr,
    TryGetError,
};
use serde_json::Value;
use sqlx::{error as sqlx_error, types::Json, Error as SqlxError};
use std::{fmt::Display, mem::size_of, ops::ControlFlow};

const CHANNEL_SELECT: &str = "SELECT channel.id,channel.name,channel.driver_id,
    driver.driver_type || ':' || driver.version AS driver_type,channel.collection_type,
    channel.period,channel.report_type,channel.status,channel.connection_policy,channel.driver_config
    FROM channel LEFT JOIN driver ON channel.driver_id=driver.id";

/// Capacity failures remain distinct from corrupt persisted data and invalid paging.
#[derive(Debug, thiserror::Error)]
pub(crate) enum ReadError {
    /// Preserve database acquisition, decoding and persisted-domain failures.
    #[error(transparent)]
    Storage(#[from] StorageError),
    /// The original receiving domain or a fallible receiving allocation refused growth.
    #[error("channel page receiving capacity exhausted")]
    Capacity,
    /// The observed count cannot be represented by the page metadata.
    #[error(transparent)]
    PageCount(#[from] PageWindowError),
}

impl From<DbErr> for ReadError {
    fn from(error: DbErr) -> Self {
        Self::Storage(StorageError::database(error))
    }
}

impl ReadError {
    /// Match ChannelConfigurationRepository::list's original outer error adaptation.
    fn configuration(error: impl Display) -> Self {
        DbErr::Custom(error.to_string()).into()
    }

    /// Apply the original configuration error wrapper without changing capacity failures.
    fn configuration_phase(self) -> Self {
        match self {
            Self::Storage(StorageError::DBError(error)) => Self::configuration(error),
            other => other,
        }
    }

    /// Publication repository failures originally pass through NGError then DbErr::Custom.
    fn publication_phase(self) -> Self {
        match self {
            Self::Storage(StorageError::DBError(error))
                if matches!(error.downcast_ref::<DbErr>(), Some(DbErr::Custom(_))) =>
            {
                Self::Storage(StorageError::DBError(error))
            }
            Self::Storage(error) => DbErr::Custom(NGError::from(error).to_string()).into(),
            other => other,
        }
    }

    /// Reproduce the original persisted-publication digest rejection.
    fn invalid_publication_digest() -> Self {
        DbErr::Custom(NGError::Error("persisted publication digest is invalid".into()).to_string())
            .into()
    }
}

fn database_error(error: SqlxError) -> ReadError {
    DbErr::Query(RuntimeErr::SqlxError(error.into())).into()
}

fn acquire_error(error: SqlxError) -> ReadError {
    match error {
        SqlxError::PoolTimedOut => DbErr::ConnectionAcquire(ConnAcquireErr::Timeout),
        SqlxError::PoolClosed => DbErr::ConnectionAcquire(ConnAcquireErr::ConnectionClosed),
        other => DbErr::Conn(RuntimeErr::SqlxError(other.into())),
    }
    .into()
}

fn native(row: &QueryResult) -> Result<&SqliteRow, ReadError> {
    row.try_as_sqlite_row().ok_or_else(|| {
        DbErr::BackendNotSupported {
            db: "non-SQLite",
            ctx: "channel receiving snapshot",
        }
        .into()
    })
}

fn text<'a>(row: &'a QueryResult, column: &str) -> Result<&'a str, ReadError> {
    optional_text(row, column)?
        .ok_or_else(|| DbErr::from(TryGetError::Null(format!("{column:?}"))).into())
}

fn optional_text<'a>(row: &'a QueryResult, column: &str) -> Result<Option<&'a str>, ReadError> {
    let native = native(row)?;
    let raw = native.try_get_raw(column).map_err(database_error)?;
    if !raw.is_null() && !<Option<String> as Type<Sqlite>>::compatible(&raw.type_info()) {
        return Err(database_error(SqlxError::ColumnDecode {
            index: format!("{column:?}"),
            source: sqlx_error::mismatched_types::<Sqlite, Option<String>>(&raw.type_info()),
        }));
    }
    native.try_get_unchecked(column).map_err(database_error)
}

/// The two existing JSON columns keep SQL NULL/TEXT checks and native JSON errors.
#[derive(Clone, Copy)]
enum ChannelJson {
    /// Persisted policy JSON, decoded through Value before ConnectionPolicy validation.
    ConnectionPolicy,
    /// Opaque driver configuration JSON with native Value number and duplicate-key rules.
    DriverConfig,
}

impl ChannelJson {
    fn column(self) -> &'static str {
        match self {
            Self::ConnectionPolicy => "connection_policy",
            Self::DriverConfig => "driver_config",
        }
    }

    fn decode(
        self,
        row: &QueryResult,
        decode: &mut TopologyJsonDecoder<'_>,
    ) -> Result<Value, TopologyReadError> {
        let bytes = self.borrow(row)?;
        decode(bytes).map_err(|error| match error {
            TopologyJsonError::Capacity => TopologyReadError::Capacity,
            TopologyJsonError::Decode(error) => {
                StorageError::database(DbErr::Query(RuntimeErr::SqlxError(
                    SqlxError::ColumnDecode {
                        index: format!("{:?}", self.column()),
                        source: Box::new(error),
                    }
                    .into(),
                )))
                .into()
            }
        })
    }

    fn borrow(self, row: &QueryResult) -> Result<&[u8], ReadError> {
        let column = self.column();
        let native = native(row)?;
        let raw = native.try_get_raw(column).map_err(database_error)?;
        if raw.is_null() {
            return Err(DbErr::from(TryGetError::Null(format!("{column:?}"))).into());
        }
        if !<Json<Value> as Type<Sqlite>>::compatible(&raw.type_info()) {
            return Err(database_error(SqlxError::ColumnDecode {
                index: format!("{column:?}"),
                source: sqlx_error::mismatched_types::<Sqlite, Option<Value>>(&raw.type_info()),
            }));
        }
        native.try_get_unchecked(column).map_err(database_error)
    }
}

/// A borrowed row is valid only while the snapshot retains its native SQLite lease.
struct ChannelRow<'a>(&'a QueryResult);

impl ChannelRowView for ChannelRow<'_> {
    fn connection_policy(
        &self,
        decode: &mut TopologyJsonDecoder<'_>,
    ) -> Result<ConnectionPolicy, TopologyReadError> {
        let value = ChannelJson::ConnectionPolicy.decode(self.0, decode)?;
        let policy: ConnectionPolicy = serde_json::from_value(value)
            .map_err(|error| StorageError::database(DbErr::Json(error.to_string())))?;
        policy
            .validate()
            .map_err(|error| StorageError::database(DbErr::Type(error.to_string())))?;
        Ok(policy)
    }

    fn driver_config(
        &self,
        decode: &mut TopologyJsonDecoder<'_>,
    ) -> Result<Value, TopologyReadError> {
        ChannelJson::DriverConfig.decode(self.0, decode)
    }

    fn fields(&self) -> Result<ChannelFields<'_>, TopologyReadError> {
        self.fixed_fields().map_err(TopologyReadError::from)
    }
}

impl ChannelRow<'_> {
    fn fixed_fields(&self) -> Result<ChannelFields<'_>, ReadError> {
        Ok(ChannelFields {
            id: self.0.try_get("", "id")?,
            name: text(self.0, "name")?,
            driver_id: self.0.try_get("", "driver_id")?,
            driver_type: text(self.0, "driver_type")?,
            collection_type: self
                .0
                .try_get::<CollectionType>("", "collection_type")?
                .into(),
            period: self.0.try_get("", "period")?,
            report_type: self.0.try_get::<ReportType>("", "report_type")?.into(),
            status: self.0.try_get::<Status>("", "status")?.into(),
        })
    }
}

/// A view into one retained configuration batch, valid until the next mutable phase call.
struct ConfigurationRow<'a>(&'a QueryResult);
impl<'a> ConfigurationRow<'a> {
    /// Decode fields only; validate all models after every configuration batch is received.
    fn fields(&self) -> Result<ConfigurationFields<&'a str>, ReadError> {
        Ok(ConfigurationFields {
            channel_id: self.0.try_get("", "channel_id")?,
            desired_revision: self.0.try_get("", "desired_revision")?,
            applied_revision: self.0.try_get("", "applied_revision")?,
            state: self.0.try_get::<ConfigurationState>("", "state")?.into(),
            last_error: optional_text(self.0, "last_error")?,
            updated_at: self.0.try_get("", "updated_at")?,
        })
    }
}

/// A view into a retained publication batch, valid only while its row remains borrowed.
struct PublicationRow<'a>(&'a QueryResult);
impl<'a> PublicationRow<'a> {
    /// Decode original revision types and digests before borrowing the remaining metadata.
    fn fields(&self) -> Result<PublicationFields<'a>, ReadError> {
        let desired_revision: i64 = self.0.try_get("", "desired_revision")?;
        let base_revision: Option<i64> = self.0.try_get("", "base_revision")?;
        Ok(PublicationFields {
            channel_id: self.0.try_get("", "channel_id")?,
            desired_revision,
            base_revision,
            source_digest: text(self.0, "source_digest")?
                .parse()
                .map_err(|_| ReadError::invalid_publication_digest())?,
            preview_digest: text(self.0, "preview_digest")?
                .parse()
                .map_err(|_| ReadError::invalid_publication_digest())?,
            published_by: text(self.0, "published_by")?,
            created_at: self.0.try_get("", "created_at")?,
        })
    }
}

/// A page is bounded to 500 channels and can capture both associated row sets before releasing
/// its read transaction. A list can be larger and reads each batch as the receiver advances.
enum ChannelRelations {
    Batched(DatabaseConnection),
    Page {
        configurations: Option<Result<Buffer<QueryResult>, ReadError>>,
        publications: Option<Result<Buffer<QueryResult>, ReadError>>,
    },
}

impl ChannelRelations {
    async fn capture(
        snapshot: &mut ReadSnapshot<'_>,
        rows: &Buffer<QueryResult>,
        original: &ByteBudget,
    ) -> Self {
        let mut ids = Buffer::default();
        let configurations = async {
            for row in rows.iter() {
                ChannelSnapshot::push(&mut ids, original, row.try_get::<i32>("", "id")?)?;
            }
            if ids.is_empty() {
                return Ok(Buffer::default());
            }
            let (placeholders, arguments) =
                ChannelSnapshot::identifiers(ids.iter().copied(), ids.len(), original)?;
            ChannelSnapshot::select_rows(
                snapshot,
                original,
                Self::configuration_sql(&placeholders),
                arguments,
            )
            .await
        }
        .await;
        // Defer each captured error until the same receiver phase that originally consumed it.
        let publications = if configurations.is_ok() && !ids.is_empty() {
            Some(
                async {
                    let (placeholders, arguments) =
                        ChannelSnapshot::identifiers(ids.iter().copied(), ids.len(), original)?;
                    ChannelSnapshot::select_rows(
                        snapshot,
                        original,
                        Self::publication_sql(&placeholders),
                        arguments,
                    )
                    .await
                }
                .await,
            )
        } else {
            None
        };
        Self::Page {
            configurations: Some(configurations),
            publications,
        }
    }

    fn configuration_sql(placeholders: &str) -> String {
        format!("SELECT channel_id,desired_revision,applied_revision,state,last_error,updated_at FROM channel_configuration WHERE channel_id IN ({placeholders}) ORDER BY channel_id ASC")
    }

    fn publication_sql(placeholders: &str) -> String {
        format!("SELECT p.channel_id,p.desired_revision,p.base_revision,p.source_digest,p.preview_digest,p.published_by,p.created_at FROM engineering_publication p JOIN channel_configuration c ON p.channel_id=c.channel_id AND p.desired_revision=c.desired_revision WHERE p.channel_id IN ({placeholders})")
    }
}

/// Native rows and every receiving array retain their original owners across phases.
///
/// Decode every `rows()` entry first, then call `finish_channels()`. Receive and decode
/// all configuration batches before validating models and constructing views. Only then
/// receive publication batches, decoding each batch before requesting the next one.
/// Missing-configuration and desired-revision matching belong after those phases.
pub(crate) struct ChannelSnapshot {
    rows: Buffer<QueryResult>,
    channel_ids: Buffer<i32>,
    configuration_ids: Buffer<i32>,
    configurations: Buffer<QueryResult>,
    publications: Buffer<QueryResult>,
    relations: ChannelRelations,
    receiving: Shared<DataLease>,
    configuration_offset: usize,
    publication_offset: usize,
    pagination: Option<TopologyPageBounds>,
}

impl ChannelSnapshot {
    /// Capture count, channels, configuration and publication before handing off to Web.
    /// Receiving arrays grow from actual rows under the supplied original byte domain.
    pub(crate) async fn page(
        db: DatabaseConnection,
        params: ChannelPageQuery,
        receiving: &Shared<DataLease>,
    ) -> Result<Self, ReadError> {
        let window = params.window;
        let page_size = window.page_size();
        Self::sqlite(&db)?;
        let filter = match (params.name.is_some(), params.status.is_some()) {
            (false, false) => "",
            (true, false) => " WHERE channel.name LIKE ?",
            (false, true) => " WHERE channel.status = ?",
            (true, true) => " WHERE channel.name LIKE ? AND channel.status = ?",
        };
        let count_sql = format!("SELECT COUNT(*) FROM channel{filter}");
        let connection = db
            .get_sqlite_connection_pool()
            .acquire()
            .await
            .map_err(acquire_error)?;
        let (total, rows, relations) =
            ReadSnapshot::page(connection, database_error, async |snapshot| {
                let count: i64 = {
                    sqlx::query_with::<Sqlite, _>(
                        sqlx::AssertSqlSafe(count_sql),
                        Self::filters(&params, receiving.budget())?,
                    )
                    .fetch_one(&mut *snapshot.connection)
                    .await
                    .map_err(database_error)?
                    .try_get(0)
                    .map_err(database_error)?
                };
                let total = u64::try_from(count)
                    .map_err(|_| DbErr::Type("negative channel count".into()))?;
                let descending = params.sort.sort_order == Some(SortOrder::Desc);
                let order = match (params.sort.sort_by.as_deref(), descending) {
                    (Some("name"), false) => "channel.name ASC, channel.id ASC",
                    (Some("name"), true) => "channel.name DESC, channel.id ASC",
                    (Some("id"), true) => "channel.id DESC",
                    _ => "channel.id ASC",
                };
                // Only trusted SQL fragments are formatted; user text is an owned parameter.
                let sql = format!("{CHANNEL_SELECT}{filter} ORDER BY {order} LIMIT ? OFFSET ?");
                let mut arguments = Self::filters(&params, receiving.budget())?;
                arguments
                    .add(i64::from(page_size))
                    .map_err(SqlxError::Encode)
                    .map_err(database_error)?;
                arguments
                    .add(window.offset())
                    .map_err(SqlxError::Encode)
                    .map_err(database_error)?;
                let rows = Self::select_rows(snapshot, receiving.budget(), sql, arguments).await?;
                let relations =
                    ChannelRelations::capture(snapshot, &rows, receiving.budget()).await;
                Ok((total, rows, relations))
            })
            .await?;
        Ok(Self {
            rows,
            channel_ids: Buffer::default(),
            configuration_ids: Buffer::default(),
            configurations: Buffer::default(),
            publications: Buffer::default(),
            relations,
            receiving: receiving.clone(),
            configuration_offset: 0,
            publication_offset: 0,
            pagination: Some(TopologyPageBounds {
                total,
                pages: window.page_count(total)?,
                page: window.page(),
                page_size,
            }),
        })
    }

    /// Read every channel with the original list default of name ASC, then id ASC.
    /// Unknown sort fields ignore direction and retain that same default ordering.
    pub(crate) async fn list(
        db: DatabaseConnection,
        sort: SortParams,
        receiving: &Shared<DataLease>,
    ) -> Result<Self, ReadError> {
        Self::sqlite(&db)?;
        let descending = sort.sort_order == Some(SortOrder::Desc);
        let order = match (sort.sort_by.as_deref(), descending) {
            (Some("name"), true) => "channel.name DESC, channel.id ASC",
            (Some("id"), false) => "channel.id ASC",
            (Some("id"), true) => "channel.id DESC",
            _ => "channel.name ASC, channel.id ASC",
        };
        let sql = format!("{CHANNEL_SELECT} ORDER BY {order}");
        let mut rows = Buffer::default();
        Self::read_rows(
            &db,
            receiving.budget(),
            sql,
            SqliteArguments::default(),
            &mut rows,
        )
        .await?;
        Ok(Self::selected(db, rows, receiving))
    }

    /// Read one original channel row; absence is distinct from later missing configuration.
    /// All selected JSON and enrichment validation remains in the receiving phases.
    pub(crate) async fn detail(
        db: DatabaseConnection,
        id: i32,
        receiving: &Shared<DataLease>,
    ) -> Result<Option<Self>, ReadError> {
        Self::sqlite(&db)?;
        let owner = Shared::try_new(receiving.budget(), || {
            DataLease::from(ByteLease::new(receiving.budget().clone()))
        })
        .map_err(|_| ReadError::Capacity)?;
        let mut arguments = SqliteArguments::default();
        arguments
            .retain_data(&owner)
            .map_err(|_| ReadError::Capacity)?;
        owner
            .grow(size_of::<i32>())
            .map_err(|_| ReadError::Capacity)?;
        arguments
            .add(id)
            .map_err(SqlxError::Encode)
            .map_err(database_error)?;
        let sql = format!("{CHANNEL_SELECT} WHERE channel.id = ? LIMIT 1");
        let mut rows = Buffer::default();
        Self::read_rows(&db, receiving.budget(), sql, arguments, &mut rows).await?;
        if rows.is_empty() {
            return Ok(None);
        }
        Ok(Some(Self::selected(db, rows, receiving)))
    }

    fn sqlite(db: &DatabaseConnection) -> Result<(), ReadError> {
        if matches!(
            &db.inner,
            DatabaseConnectionType::SqlxSqlitePoolConnection(_)
        ) {
            Ok(())
        } else {
            Err(DbErr::BackendNotSupported {
                db: "non-SQLite",
                ctx: "channel receiving snapshot",
            }
            .into())
        }
    }

    fn selected(
        db: DatabaseConnection,
        rows: Buffer<QueryResult>,
        receiving: &Shared<DataLease>,
    ) -> Self {
        Self {
            rows,
            channel_ids: Buffer::default(),
            configuration_ids: Buffer::default(),
            configurations: Buffer::default(),
            publications: Buffer::default(),
            relations: ChannelRelations::Batched(db),
            receiving: receiving.clone(),
            configuration_offset: 0,
            publication_offset: 0,
            pagination: None,
        }
    }

    /// Call only after every selected channel DTO has decoded; retain IDs and retire raw JSON rows.
    fn finish_channel_rows(&mut self) -> Result<(), ReadError> {
        if matches!(self.relations, ChannelRelations::Page { .. }) {
            self.rows = Buffer::default();
            return Ok(());
        }
        if self.rows.is_empty() {
            return Ok(());
        }
        let mut ids = Buffer::default();
        for row in self.rows.iter() {
            Self::push(
                &mut ids,
                self.receiving.budget(),
                row.try_get::<i32>("", "id")?,
            )?;
        }
        self.channel_ids = ids;
        self.rows = Buffer::default();
        Ok(())
    }

    /// Preserve sorted/deduplicated 500-ID configuration batches, without a pageSize allocation.
    /// Call after `finish_channels()`; `false` ends this phase and retires its last raw batch.
    async fn read_configuration_batch(&mut self) -> Result<bool, ReadError> {
        let db = match &mut self.relations {
            ChannelRelations::Page { configurations, .. } => {
                self.configurations = configurations.take().transpose()?.unwrap_or_default();
                return Ok(!self.configurations.is_empty());
            }
            ChannelRelations::Batched(db) => db,
        };
        if self.configuration_ids.is_empty() && !self.channel_ids.is_empty() {
            for id in self.channel_ids.iter().copied() {
                Self::push(&mut self.configuration_ids, self.receiving.budget(), id)?;
            }
            self.configuration_ids.sort_unstable();
            self.configuration_ids.dedup();
        }
        self.configurations = Buffer::default();
        if self.configuration_offset >= self.configuration_ids.len() {
            return Ok(false);
        }
        let end = self
            .configuration_offset
            .saturating_add(500)
            .min(self.configuration_ids.len());
        let ids = &self.configuration_ids[self.configuration_offset..end];
        let (placeholders, arguments) =
            Self::identifiers(ids.iter().copied(), ids.len(), self.receiving.budget())?;
        let sql = ChannelRelations::configuration_sql(&placeholders);
        Self::read_rows(
            db,
            self.receiving.budget(),
            sql,
            arguments,
            &mut self.configurations,
        )
        .await?;
        self.configuration_offset = end;
        Ok(true)
    }

    /// Read original-order 512-ID publication batches only after all configurations validate.
    /// Decode each returned batch before advancing; `false` retires the final raw batch.
    async fn read_publication_batch(&mut self) -> Result<bool, ReadError> {
        let db = match &mut self.relations {
            ChannelRelations::Page { publications, .. } => {
                self.publications = publications.take().transpose()?.unwrap_or_default();
                return Ok(!self.publications.is_empty());
            }
            ChannelRelations::Batched(db) => db,
        };
        self.publications = Buffer::default();
        if self.publication_offset >= self.channel_ids.len() {
            return Ok(false);
        }
        let end = self
            .publication_offset
            .saturating_add(512)
            .min(self.channel_ids.len());
        let ids = &self.channel_ids[self.publication_offset..end];
        let (placeholders, arguments) =
            Self::identifiers(ids.iter().copied(), ids.len(), self.receiving.budget())?;
        let sql = ChannelRelations::publication_sql(&placeholders);
        Self::read_rows(
            db,
            self.receiving.budget(),
            sql,
            arguments,
            &mut self.publications,
        )
        .await?;
        self.publication_offset = end;
        Ok(true)
    }

    fn filters(
        params: &ChannelPageQuery,
        original: &ByteBudget,
    ) -> Result<SqliteArguments, ReadError> {
        let owner = Shared::try_new(original, || {
            DataLease::from(ByteLease::new(original.clone()))
        })
        .map_err(|_| ReadError::Capacity)?;
        let mut arguments = SqliteArguments::default();
        arguments
            .retain_data(&owner)
            .map_err(|_| ReadError::Capacity)?;
        arguments.reserve(4, 0);
        if let Some(name) = &params.name {
            let bytes = name.len().checked_add(2).ok_or(ReadError::Capacity)?;
            owner.grow(bytes).map_err(|_| ReadError::Capacity)?;
            let mut pattern = String::new();
            pattern
                .try_reserve_exact(bytes)
                .map_err(|_| ReadError::Capacity)?;
            if pattern.capacity() != bytes {
                return Err(ReadError::Capacity);
            }
            pattern.push('%');
            pattern.push_str(name);
            pattern.push('%');
            arguments
                .add(pattern)
                .map_err(SqlxError::Encode)
                .map_err(database_error)?;
        }
        if let Some(status) = params.status {
            arguments
                .add(status)
                .map_err(SqlxError::Encode)
                .map_err(database_error)?;
        }
        Ok(arguments)
    }

    fn identifiers(
        ids: impl Iterator<Item = i32>,
        length: usize,
        original: &ByteBudget,
    ) -> Result<(String, SqliteArguments), ReadError> {
        let owner = Shared::try_new(original, || {
            DataLease::from(ByteLease::new(original.clone()))
        })
        .map_err(|_| ReadError::Capacity)?;
        let mut arguments = SqliteArguments::default();
        arguments
            .retain_data(&owner)
            .map_err(|_| ReadError::Capacity)?;
        owner
            .grow(
                length
                    .checked_mul(size_of::<i32>())
                    .ok_or(ReadError::Capacity)?,
            )
            .map_err(|_| ReadError::Capacity)?;
        arguments.reserve(length, 0);
        let mut placeholders = String::new();
        placeholders
            .try_reserve_exact(length.checked_mul(2).ok_or(ReadError::Capacity)?)
            .map_err(|_| ReadError::Capacity)?;
        for (index, id) in ids.enumerate() {
            if index != 0 {
                placeholders.push(',');
            }
            placeholders.push('?');
            arguments
                .add(id)
                .map_err(SqlxError::Encode)
                .map_err(database_error)?;
        }
        Ok((placeholders, arguments))
    }

    fn push<T>(rows: &mut Buffer<T>, original: &ByteBudget, value: T) -> Result<(), ReadError> {
        if rows.len() == rows.capacity() {
            let capacity = rows
                .capacity()
                .checked_mul(2)
                .ok_or(ReadError::Capacity)?
                .max(4);
            rows.try_grow_capacity(original, capacity)
                .map_err(|_| ReadError::Capacity)?;
        }
        rows.try_push_with(|| value)
            .map_err(|_| ReadError::Capacity)
    }

    /// Rows are admitted before collection growth; drain actual completion after a refusal.
    async fn read_rows(
        db: &DatabaseConnection,
        original: &ByteBudget,
        sql: String,
        arguments: SqliteArguments,
        rows: &mut Buffer<QueryResult>,
    ) -> Result<(), ReadError> {
        let connection = db
            .get_sqlite_connection_pool()
            .acquire()
            .await
            .map_err(acquire_error)?;
        *rows = ReadSnapshot::statement(connection, database_error, async |snapshot| {
            Self::select_rows(snapshot, original, sql, arguments).await
        })
        .await?;
        Ok(())
    }

    async fn select_rows(
        snapshot: &mut ReadSnapshot<'_>,
        original: &ByteBudget,
        sql: String,
        arguments: SqliteArguments,
    ) -> Result<Buffer<QueryResult>, ReadError> {
        snapshot
            .rows(
                original,
                sqlx::AssertSqlSafe(sql),
                arguments,
                || ReadError::Capacity,
                database_error,
                "channel snapshot did not produce exactly one completion",
            )
            .await
    }
}

#[async_trait(?Send)]
impl ChannelRows for ChannelSnapshot {
    fn pagination(&self) -> Option<TopologyPageBounds> {
        self.pagination
    }

    fn visit_channels(&self, inspect: &mut dyn FnMut(&dyn ChannelRowView) -> ControlFlow<()>) {
        for row in self.rows.iter() {
            if inspect(&ChannelRow(row)).is_break() {
                break;
            }
        }
    }

    fn finish_channels(&mut self) -> Result<(), TopologyReadError> {
        self.finish_channel_rows().map_err(TopologyReadError::from)
    }

    async fn next_configurations(&mut self) -> Result<bool, TopologyReadError> {
        self.read_configuration_batch()
            .await
            .map_err(|error| error.configuration_phase().into())
    }

    fn configuration_at(
        &self,
        index: usize,
    ) -> Option<Result<ConfigurationFields<&str>, TopologyReadError>> {
        let row = self.configurations.get(index)?;
        Some(
            ConfigurationRow(row)
                .fields()
                .map_err(|error| error.configuration_phase().into()),
        )
    }

    fn validate_configuration(
        &self,
        configuration: &ConfigurationFields<String>,
    ) -> Result<(), TopologyReadError> {
        configuration
            .state
            .validate_stored(
                configuration.desired_revision,
                configuration.applied_revision,
                configuration.last_error.as_deref(),
            )
            .map_err(|error| ReadError::configuration(DbErr::Type(error.to_string())).into())
    }

    async fn next_publications(&mut self) -> Result<bool, TopologyReadError> {
        self.read_publication_batch()
            .await
            .map_err(|error| error.publication_phase().into())
    }

    fn publication_at(
        &self,
        index: usize,
    ) -> Option<Result<PublicationFields<'_>, TopologyReadError>> {
        let row = self.publications.get(index)?;
        Some(
            PublicationRow(row)
                .fields()
                .map_err(|error| error.publication_phase().into()),
        )
    }
}

impl From<ReadError> for TopologyReadError {
    fn from(error: ReadError) -> Self {
        match error {
            ReadError::Storage(error) => Self::Storage(error),
            ReadError::Capacity => Self::Capacity,
            ReadError::PageCount(error) => Self::PageCount(error),
        }
    }
}
