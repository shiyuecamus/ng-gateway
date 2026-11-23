//! Channel read snapshots; database rows never escape through the Web API.

use futures_util::StreamExt;
use ng_gateway_error::storage::StorageError;
use ng_gateway_models::{
    domain::{
        channel::ChannelPageParams,
        common::{SortOrder, SortParams},
        configuration::ConfigurationState,
    },
    enums::common::{CollectionType, ReportType, Status},
};
use ng_gateway_runtime::{
    admission::{ByteBudget, ByteLease, DataLease},
    allocation::{Buffer, Shared},
};
use sea_orm::{
    prelude::DateTimeUtc,
    sqlx::{
        self,
        sqlite::{SqliteArguments, SqliteRow},
        Arguments, Either, Executor, Row, Sqlite, Type, ValueRef,
    },
    ConnAcquireErr, DatabaseConnection, DatabaseConnectionType, DbErr, QueryResult, RuntimeErr,
    TryGetError,
};
use std::mem::size_of;

/// Capacity failures remain distinct from corrupt persisted data and invalid paging.
#[derive(Debug, thiserror::Error)]
pub enum ReadError {
    /// Preserve database acquisition, decoding and persisted-domain failures.
    #[error(transparent)]
    Storage(#[from] StorageError),
    /// The original receiving domain or a fallible receiving allocation refused growth.
    #[error("channel page receiving capacity exhausted")]
    Capacity,
    /// Required paging values are absent, zero, or have an unrepresentable SQLite offset.
    #[error("page and pageSize must be positive and their offset must fit SQLite")]
    InvalidPage,
}

impl From<DbErr> for ReadError {
    fn from(error: DbErr) -> Self {
        Self::Storage(error.into())
    }
}

impl ReadError {
    /// Match ChannelConfigurationRepository::list's original outer error adaptation.
    pub fn configuration(error: DbErr) -> Self {
        DbErr::Custom(error.to_string()).into()
    }

    /// Apply the original configuration error wrapper without changing capacity failures.
    pub fn configuration_phase(self) -> Self {
        match self {
            Self::Storage(StorageError::DBError(error)) => Self::configuration(error),
            other => other,
        }
    }

    /// Publication repository failures originally pass through NGError then DbErr::Custom.
    pub fn publication_phase(self) -> Self {
        match self {
            Self::Storage(StorageError::DBError(DbErr::Custom(message))) => {
                DbErr::Custom(message).into()
            }
            Self::Storage(error) => {
                DbErr::Custom(ng_gateway_error::NGError::from(error).to_string()).into()
            }
            other => other,
        }
    }

    /// Reproduce the original persisted-publication digest rejection.
    pub fn invalid_publication_digest() -> Self {
        DbErr::Custom(
            ng_gateway_error::NGError::Error("persisted publication digest is invalid".into())
                .to_string(),
        )
        .into()
    }
}

fn database_error(error: sqlx::Error) -> ReadError {
    DbErr::Query(RuntimeErr::SqlxError(error.into())).into()
}

fn acquire_error(error: sqlx::Error) -> ReadError {
    match error {
        sqlx::Error::PoolTimedOut => DbErr::ConnectionAcquire(ConnAcquireErr::Timeout),
        sqlx::Error::PoolClosed => DbErr::ConnectionAcquire(ConnAcquireErr::ConnectionClosed),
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
        return Err(database_error(sqlx::Error::ColumnDecode {
            index: format!("{column:?}"),
            source: sqlx::error::mismatched_types::<Sqlite, Option<String>>(&raw.type_info()),
        }));
    }
    native.try_get_unchecked(column).map_err(database_error)
}

/// The two existing JSON columns keep SQL NULL/TEXT checks and native JSON errors.
#[derive(Clone, Copy)]
pub enum ChannelJson {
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

    /// Preserve the storage decode error category without exposing a SQLx type to Web.
    pub fn decode_error(self, error: serde_json::Error) -> StorageError {
        DbErr::Query(RuntimeErr::SqlxError(
            sqlx::Error::ColumnDecode {
                index: format!("{:?}", self.column()),
                source: Box::new(error),
            }
            .into(),
        ))
        .into()
    }

    fn borrow(self, row: &QueryResult) -> Result<&[u8], ReadError> {
        let column = self.column();
        let native = native(row)?;
        let raw = native.try_get_raw(column).map_err(database_error)?;
        if raw.is_null() {
            return Err(DbErr::from(TryGetError::Null(format!("{column:?}"))).into());
        }
        if !<sqlx::types::Json<serde_json::Value> as Type<Sqlite>>::compatible(&raw.type_info()) {
            return Err(database_error(sqlx::Error::ColumnDecode {
                index: format!("{column:?}"),
                source: sqlx::error::mismatched_types::<Sqlite, Option<serde_json::Value>>(
                    &raw.type_info(),
                ),
            }));
        }
        native.try_get_unchecked(column).map_err(database_error)
    }
}

/// A borrowed row is valid only while the snapshot retains its native SQLite lease.
pub struct ChannelRow<'a>(&'a QueryResult);

/// Fixed channel fields and borrowed text from the original selected row.
pub struct ChannelFields<'a> {
    /// Persisted channel identity.
    pub id: i32,
    /// Channel name; any receiving copy must be admitted before allocation.
    pub name: &'a str,
    /// Persisted driver identity.
    pub driver_id: i32,
    /// Required driver type/version projection from the original left join.
    pub driver_type: &'a str,
    /// Collection mode decoded through the existing ActiveEnum mapping.
    pub collection_type: CollectionType,
    /// Nullable persisted collection period, without a fabricated default.
    pub period: Option<u32>,
    /// Reporting mode decoded through the existing ActiveEnum mapping.
    pub report_type: ReportType,
    /// Persisted enabled/disabled state.
    pub status: Status,
}

impl ChannelRow<'_> {
    /// ConnectionPolicy is decoded before the other original ChannelInfo columns.
    pub fn policy_json(&self) -> Result<&[u8], ReadError> {
        ChannelJson::ConnectionPolicy.borrow(self.0)
    }
    /// Borrow the required driver JSON bytes after the original SQL type/NULL checks.
    pub fn driver_json(&self) -> Result<&[u8], ReadError> {
        ChannelJson::DriverConfig.borrow(self.0)
    }
    /// Preserve Value's duplicate-key behavior before the existing typed policy validation.
    pub fn policy(
        &self,
        value: serde_json::Value,
    ) -> Result<ng_gateway_sdk::southward::model::ConnectionPolicy, StorageError> {
        let policy: ng_gateway_sdk::southward::model::ConnectionPolicy =
            serde_json::from_value(value).map_err(|error| DbErr::Json(error.to_string()))?;
        policy
            .validate()
            .map_err(|error| DbErr::Type(error.to_string()))?;
        Ok(policy)
    }
    /// Decode fixed fields and borrow text after this row's policy has been validated.
    pub fn fields(&self) -> Result<ChannelFields<'_>, ReadError> {
        Ok(ChannelFields {
            id: self.0.try_get("", "id")?,
            name: text(self.0, "name")?,
            driver_id: self.0.try_get("", "driver_id")?,
            driver_type: text(self.0, "driver_type")?,
            collection_type: self.0.try_get("", "collection_type")?,
            period: self.0.try_get("", "period")?,
            report_type: self.0.try_get("", "report_type")?,
            status: self.0.try_get("", "status")?,
        })
    }
}

/// Decoded configuration fields; model-level validation remains a later whole-result phase.
pub struct ConfigurationFields<'a> {
    /// Channel owning the configuration row.
    pub channel_id: i32,
    /// Original signed revision, retained for canonical positive-revision validation.
    pub desired_revision: i64,
    /// Nullable original applied revision, without string coercion.
    pub applied_revision: Option<i64>,
    /// Original state enum; cross-field invariants have not yet been validated.
    pub state: ConfigurationState,
    /// Borrowed diagnostic; a receiving String copy requires admission.
    pub last_error: Option<&'a str>,
    /// Persisted configuration update timestamp.
    pub updated_at: DateTimeUtc,
}

/// A view into one retained configuration batch, valid until the next mutable phase call.
pub struct ConfigurationRow<'a>(&'a QueryResult);
impl ConfigurationRow<'_> {
    /// Decode fields only; validate all models after every configuration batch is received.
    pub fn fields(&self) -> Result<ConfigurationFields<'_>, ReadError> {
        Ok(ConfigurationFields {
            channel_id: self.0.try_get("", "channel_id")?,
            desired_revision: self.0.try_get("", "desired_revision")?,
            applied_revision: self.0.try_get("", "applied_revision")?,
            state: self.0.try_get("", "state")?,
            last_error: optional_text(self.0, "last_error")?,
            updated_at: self.0.try_get("", "updated_at")?,
        })
    }
}

/// Publication provenance fields from one native row, without historical request bodies.
pub struct PublicationFields<'a> {
    /// Channel owning the publication.
    pub channel_id: i32,
    /// Original signed desired revision, to be formatted only after String admission.
    pub desired_revision: i64,
    /// Original nullable base revision; this projection adds no new positivity rule.
    pub base_revision: Option<i64>,
    /// Parsed original source digest.
    pub source_digest: ng_gateway_sdk::engineering::AssetDigest,
    /// Parsed original preview digest.
    pub preview_digest: ng_gateway_sdk::engineering::AssetDigest,
    /// Borrowed publishing principal text.
    pub published_by: &'a str,
    /// Persisted publication timestamp.
    pub created_at: DateTimeUtc,
}
/// A view into a retained publication batch, valid only while its row remains borrowed.
pub struct PublicationRow<'a>(&'a QueryResult);
impl PublicationRow<'_> {
    /// Decode original revision types and digests before borrowing the remaining metadata.
    pub fn fields(&self) -> Result<PublicationFields<'_>, ReadError> {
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

/// Paging metadata belongs only to the paginated read, never to list/detail queries.
#[derive(Clone, Copy)]
pub struct PageBounds {
    /// Count from the original name/status filter, before selected rows are read.
    pub total: u64,
    /// Original page-count calculation for the requested page size.
    pub pages: u32,
    /// Validated one-based requested page.
    pub page: u32,
    /// Requested page size; receiving arrays grow only from actual rows.
    pub page_size: u32,
}

/// Native rows and every receiving array retain their original owners across phases.
///
/// Decode every `rows()` entry first, then call `finish_channels()`. Receive and decode
/// all configuration batches before validating models and constructing views. Only then
/// receive publication batches, decoding each batch before requesting the next one.
/// Missing-configuration and desired-revision matching belong after those phases.
pub struct ChannelSnapshot {
    rows: Buffer<QueryResult>,
    channel_ids: Buffer<i32>,
    configuration_ids: Buffer<i32>,
    configurations: Buffer<QueryResult>,
    publications: Buffer<QueryResult>,
    db: DatabaseConnection,
    receiving: Shared<DataLease>,
    configuration_offset: usize,
    publication_offset: usize,
    pagination: Option<PageBounds>,
}

impl ChannelSnapshot {
    /// Capture only the selected channel rows; configuration/publication remain later phases.
    /// Receiving arrays grow from actual rows under the supplied original byte domain.
    pub async fn page(
        db: DatabaseConnection,
        params: ChannelPageParams,
        receiving: &Shared<DataLease>,
    ) -> Result<Self, ReadError> {
        let page = params
            .page
            .page
            .filter(|value| *value != 0)
            .ok_or(ReadError::InvalidPage)?;
        let page_size = params
            .page
            .page_size
            .filter(|value| *value != 0)
            .ok_or(ReadError::InvalidPage)?;
        let offset = u64::from(page - 1) * u64::from(page_size);
        let offset = i64::try_from(offset).map_err(|_| ReadError::InvalidPage)?;
        Self::sqlite(&db)?;
        let filter = match (params.name.is_some(), params.status.is_some()) {
            (false, false) => "",
            (true, false) => " WHERE channel.name LIKE ?",
            (false, true) => " WHERE channel.status = ?",
            (true, true) => " WHERE channel.name LIKE ? AND channel.status = ?",
        };
        let count_sql = format!("SELECT COUNT(*) FROM channel{filter}");
        let count: i64 = {
            let mut connection = db
                .get_sqlite_connection_pool()
                .acquire()
                .await
                .map_err(acquire_error)?;
            sqlx::query_with::<Sqlite, _>(
                sqlx::AssertSqlSafe(count_sql),
                Self::filters(&params, receiving.budget())?,
            )
            .fetch_one(&mut *connection)
            .await
            .map_err(database_error)?
            .try_get(0)
            .map_err(database_error)?
        };
        let total =
            u64::try_from(count).map_err(|_| DbErr::Type("negative channel count".into()))?;
        let descending = params.sort.sort_order == Some(SortOrder::Desc);
        let order = match (params.sort.sort_by.as_deref(), descending) {
            (Some("name"), false) => "channel.name ASC, channel.id ASC",
            (Some("name"), true) => "channel.name DESC, channel.id ASC",
            (Some("id"), true) => "channel.id DESC",
            _ => "channel.id ASC",
        };
        // Only trusted SQL fragments are formatted; user text is an owned parameter.
        let sql = format!("SELECT channel.id,channel.name,channel.driver_id,driver.driver_type || ':' || driver.version AS driver_type,channel.collection_type,channel.period,channel.report_type,channel.status,channel.connection_policy,channel.driver_config FROM channel LEFT JOIN driver ON channel.driver_id=driver.id{filter} ORDER BY {order} LIMIT ? OFFSET ?");
        let mut arguments = Self::filters(&params, receiving.budget())?;
        arguments
            .add(i64::from(page_size))
            .map_err(sqlx::Error::Encode)
            .map_err(database_error)?;
        arguments
            .add(offset)
            .map_err(sqlx::Error::Encode)
            .map_err(database_error)?;
        let mut rows = Buffer::default();
        Self::read_rows(&db, receiving.budget(), sql, arguments, &mut rows).await?;
        Ok(Self {
            rows,
            channel_ids: Buffer::default(),
            configuration_ids: Buffer::default(),
            configurations: Buffer::default(),
            publications: Buffer::default(),
            db,
            receiving: receiving.clone(),
            configuration_offset: 0,
            publication_offset: 0,
            pagination: Some(PageBounds {
                total,
                pages: ((total as f64) / (page_size as f64)).ceil() as u32,
                page,
                page_size,
            }),
        })
    }

    /// Read every channel with the original list default of name ASC, then id ASC.
    /// Unknown sort fields ignore direction and retain that same default ordering.
    pub async fn list(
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
        let sql = format!("SELECT channel.id,channel.name,channel.driver_id,driver.driver_type || ':' || driver.version AS driver_type,channel.collection_type,channel.period,channel.report_type,channel.status,channel.connection_policy,channel.driver_config FROM channel LEFT JOIN driver ON channel.driver_id=driver.id ORDER BY {order}");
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
    pub async fn detail(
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
            .map_err(sqlx::Error::Encode)
            .map_err(database_error)?;
        let sql = "SELECT channel.id,channel.name,channel.driver_id,driver.driver_type || ':' || driver.version AS driver_type,channel.collection_type,channel.period,channel.report_type,channel.status,channel.connection_policy,channel.driver_config FROM channel LEFT JOIN driver ON channel.driver_id=driver.id WHERE channel.id = ? LIMIT 1".to_owned();
        let mut rows = Buffer::default();
        Self::read_rows(&db, receiving.budget(), sql, arguments, &mut rows).await?;
        if rows.is_empty() {
            return Ok(None);
        }
        Ok(Some(Self::selected(db, rows, receiving)))
    }

    /// Return the original page metadata only for the paginated entry point.
    pub fn pagination(&self) -> Option<PageBounds> {
        self.pagination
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
            db,
            receiving: receiving.clone(),
            configuration_offset: 0,
            publication_offset: 0,
            pagination: None,
        }
    }

    /// Borrow channel rows before `finish_channels()` retires their native storage.
    pub fn rows(&self) -> impl ExactSizeIterator<Item = ChannelRow<'_>> {
        self.rows.iter().map(ChannelRow)
    }
    /// Borrow only the batch most recently received by `next_configurations()`.
    pub fn configurations(&self) -> impl ExactSizeIterator<Item = ConfigurationRow<'_>> {
        self.configurations.iter().map(ConfigurationRow)
    }
    /// Borrow only the batch most recently received by `next_publications()`.
    pub fn publications(&self) -> impl ExactSizeIterator<Item = PublicationRow<'_>> {
        self.publications.iter().map(PublicationRow)
    }

    /// Call only after every selected channel DTO has decoded; retain IDs and retire raw JSON rows.
    pub fn finish_channels(&mut self) -> Result<(), ReadError> {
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
    pub async fn next_configurations(&mut self) -> Result<bool, ReadError> {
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
        let sql = format!("SELECT channel_id,desired_revision,applied_revision,state,last_error,updated_at FROM channel_configuration WHERE channel_id IN ({placeholders}) ORDER BY channel_id ASC");
        Self::read_rows(
            &self.db,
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
    pub async fn next_publications(&mut self) -> Result<bool, ReadError> {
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
        let sql = format!("SELECT p.channel_id,p.desired_revision,p.base_revision,p.source_digest,p.preview_digest,p.published_by,p.created_at FROM engineering_publication p JOIN channel_configuration c ON p.channel_id=c.channel_id AND p.desired_revision=c.desired_revision WHERE p.channel_id IN ({placeholders})");
        Self::read_rows(
            &self.db,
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
        params: &ChannelPageParams,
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
                .map_err(sqlx::Error::Encode)
                .map_err(database_error)?;
        }
        if let Some(status) = params.status {
            arguments
                .add(status)
                .map_err(sqlx::Error::Encode)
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
                .map_err(sqlx::Error::Encode)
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
        let mut connection = db
            .get_sqlite_connection_pool()
            .acquire()
            .await
            .map_err(acquire_error)?;
        let mut first_error = None;
        let mut completions = 0usize;
        {
            let mut results = (&mut *connection).fetch_many(sqlx::query_with::<Sqlite, _>(
                sqlx::AssertSqlSafe(sql),
                arguments,
            ));
            while let Some(result) = results.next().await {
                match result {
                    Ok(Either::Right(row)) if first_error.is_none() => {
                        if let Err(error) = Self::push(rows, original, row.into()) {
                            first_error = Some(error);
                        }
                    }
                    Ok(Either::Right(_)) => {}
                    Ok(Either::Left(_)) => completions = completions.saturating_add(1),
                    Err(error) if first_error.is_none() => {
                        first_error = Some(database_error(error))
                    }
                    Err(_) => {}
                }
            }
        }
        if let Some(error) = first_error {
            return Err(error);
        }
        if completions != 1 {
            connection.close().await.map_err(database_error)?;
            return Err(database_error(sqlx::Error::Protocol(
                "channel snapshot did not produce exactly one completion".into(),
            )));
        }
        Ok(())
    }
}
