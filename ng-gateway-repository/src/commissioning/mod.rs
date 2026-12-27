//! Owner-scoped engineering snapshots and draft mutations on the installation writer.

mod access;
pub(crate) mod archive;
mod candidates;
mod comparison;
pub(crate) mod edits;
mod history;
mod inventory;
mod prune;
mod publication;
pub(crate) mod read;
mod retirement;
mod selection;
mod source;
mod storage;
mod verification;
mod write;

use self::{retirement::Retirement, write::Mutation};
use crate::{auth_identity::AuthIdentityRepository, writer::SqliteWriter};
use async_trait::async_trait;
use futures_util::TryStreamExt;
use ng_gateway_domain::{
    domain::commissioning::{
        iec61850::{Project, Stored, WorksheetOrigin},
        invalid,
        limits::{Assessed, CommissioningSettings},
        publication::{ChangeId, Preview, Receipt, ReviewContext},
        task::{ChannelScope, StationAddress},
        verification::{Fact, Inspection, Page, Query, RunId, Start, Window},
        Authority, CandidatePage, Draft, DraftVersion, Edit, NewDraft, PageRequest, Source,
    },
    domain::control::access::{Access, Address, SetAccess},
    error::{
        auth::AuthError, engineering::EngineeringError, storage::StorageError, NGError, NGResult,
    },
    ports::commissioning::{Candidate, CommissioningStore},
};
use ng_gateway_runtime::admission::ByteBudget;
use sea_orm::{
    ConnectionTrait, DatabaseBackend, DatabaseConnection, DatabaseTransaction, QueryResult,
    Statement, StreamTrait, TransactionTrait, TryGetable, Value,
};
use serde::de::DeserializeOwned;
use sha2::{Digest, Sha256};
use std::{net::SocketAddr, str::FromStr, sync::Arc, time::Instant};
use uuid::Uuid;

/// Read at the actual SQL boundary, including after admission and queueing.
/// An expiry equal to this timestamp is already expired.
pub(crate) fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

/// A repository port tied to the same installation and writer as configuration publication.
pub(crate) struct SqliteCommissioning {
    pub(crate) db: DatabaseConnection,
    pub(crate) writer: Arc<SqliteWriter>,
    pub(crate) limits: Arc<CommissioningSettings>,
    inventories: inventory::Cache,
    compactor: Arc<tokio::sync::Semaphore>,
}

/// A checked projection of the selected, authorized SQLite image.
struct Record(QueryResult);

impl Record {
    /// Preserve the concrete storage error instead of treating malformed data as absent.
    fn field<T: TryGetable>(&self, name: &'static str) -> NGResult<T> {
        self.0
            .try_get("", name)
            .map_err(StorageError::database)
            .map_err(NGError::from)
    }

    /// Stored UUIDs must be canonical and nonzero, even in a restored database.
    fn id(&self, name: &'static str) -> NGResult<Uuid> {
        uuid(&self.field::<String>(name)?)
    }

    /// Return a typed, validated JSON column.
    fn json<T: DeserializeOwned>(&self, name: &'static str) -> NGResult<T> {
        serde_json::from_str(&self.field::<String>(name)?)
            .map_err(StorageError::database)
            .map_err(NGError::from)
    }

    /// Never truncate or pad a digest read from a database.
    fn digest(&self, name: &'static str) -> NGResult<[u8; 32]> {
        digest(self.field(name)?)
    }

    /// Decode a closed storage tag.
    fn tag<T: FromStr>(&self, name: &'static str) -> NGResult<T> {
        self.field::<String>(name)?
            .parse()
            .map_err(|_| EngineeringError::Integrity("unknown stored commissioning tag").into())
    }
}

/// Never pad or truncate a stored digest before binding it to a purpose.
fn digest(raw: Vec<u8>) -> NGResult<[u8; 32]> {
    raw.try_into()
        .map_err(|_| EngineeringError::Integrity("invalid stored commissioning identity").into())
}

/// A stable storage identity must survive a round trip without reformatting.
fn uuid(text: &str) -> NGResult<Uuid> {
    Uuid::parse_str(text)
        .ok()
        .filter(|id| !id.is_nil() && id.to_string() == text)
        .ok_or_else(|| EngineeringError::Integrity("invalid stored commissioning id").into())
}

/// Business conflicts require a new preview, not a retry against the current head.
fn conflict(message: &'static str) -> NGError {
    NGError::ConfigurationConflict(message.to_owned())
}

/// Bind untrusted values separately from the repository-owned SQL statement.
fn statement(sql: impl Into<String>, values: impl IntoIterator<Item = Value>) -> Statement {
    Statement::from_sql_and_values(DatabaseBackend::Sqlite, sql, values)
}

/// Preserve the row count, since every conditional mutation must verify its own footprint.
async fn execute(
    db: &DatabaseTransaction,
    sql: impl Into<String>,
    values: impl IntoIterator<Item = Value>,
) -> NGResult<u64> {
    Ok(db
        .execute_raw(statement(sql, values))
        .await
        .map_err(StorageError::database)?
        .rows_affected())
}

/// Reject a stale precondition without affecting any other row in the same mutation.
async fn change_one(
    db: &DatabaseTransaction,
    sql: impl Into<String>,
    values: impl IntoIterator<Item = Value>,
) -> NGResult<()> {
    apply_one(db, statement(sql, values)).await
}

/// A bound conditional statement must affect exactly the intended registration.
async fn apply_one(db: &DatabaseTransaction, command: Statement) -> NGResult<()> {
    let result = db
        .execute_raw(command)
        .await
        .map_err(StorageError::database)?;
    if result.rows_affected() != 1 {
        return Err(conflict("commissioning target changed or expired"));
    }
    Ok(())
}

/// Optional lookup with explicit absence and conversion failure modes.
async fn find(
    db: &DatabaseTransaction,
    sql: impl Into<String>,
    values: impl IntoIterator<Item = Value>,
) -> NGResult<Option<Record>> {
    Ok(db
        .query_one_raw(statement(sql, values))
        .await
        .map_err(StorageError::database)?
        .map(Record))
}

/// Read only a single required, already owner-scoped record.
async fn required(
    db: &DatabaseTransaction,
    sql: impl Into<String>,
    values: impl IntoIterator<Item = Value>,
) -> NGResult<Record> {
    find(db, sql, values)
        .await?
        .ok_or_else(|| EngineeringError::NotFound("commissioning record").into())
}

/// Validate an original grant inside the same snapshot as its protected operation.
pub(crate) async fn authorize(tx: &DatabaseTransaction, access: Authority) -> NGResult<()> {
    if access.deadline.is_some_and(|end| Instant::now() >= end) {
        return Err(EngineeringError::Deadline.into());
    }
    AuthIdentityRepository::validate_session(tx, access.session, access.policy_revision).await?;
    Ok(())
}

impl SqliteCommissioning {
    pub(crate) fn new(
        db: DatabaseConnection,
        writer: Arc<SqliteWriter>,
        limits: Arc<CommissioningSettings>,
    ) -> Self {
        Self {
            db,
            writer,
            limits,
            inventories: inventory::Cache::default(),
            compactor: Arc::new(tokio::sync::Semaphore::new(1)),
        }
    }

    /// Pin the user and authorization revision in the read snapshot.
    async fn snapshot(&self, access: Authority) -> NGResult<DatabaseTransaction> {
        let tx = self.db.begin().await.map_err(StorageError::database)?;
        authorize(&tx, access).await?;
        Ok(tx)
    }
}

#[async_trait]
impl CommissioningStore for SqliteCommissioning {
    async fn capacity(
        &self,
        access: Authority,
        original: ng_gateway_domain::domain::commissioning::limits::OriginalLimits,
    ) -> NGResult<ng_gateway_domain::domain::commissioning::limits::Capacity> {
        let tx = self.snapshot(access).await?;
        let report = storage::Storage::observe(
            &tx,
            &self.limits,
            original,
            access.session.user_id,
            now_ms(),
        )
        .await?;
        tx.commit().await.map_err(StorageError::database)?;
        Ok(report)
    }
    async fn discard_edit(
        &self,
        access: Authority,
        review: ng_gateway_domain::domain::configuration::edit::Discard,
        claim: Arc<()>,
    ) -> NGResult<()> {
        edits::DiscardReview::submit(&self.writer, access, review, claim).await
    }
    async fn inspection(&self, access: Authority, result: Inspection) -> NGResult<()> {
        verification::write::inspect(self, access, result).await
    }
    async fn begin_window(&self, start: Start, budget: ByteBudget) -> NGResult<Option<Window>> {
        verification::begin(self, start, budget).await
    }
    async fn record(&self, run: RunId, entries: &[Fact]) -> NGResult<()> {
        verification::write::record(self, run, entries).await
    }
    async fn checkpoint_gaps(&self, run: RunId, gaps: u64) -> NGResult<()> {
        verification::write::checkpoint_gaps(self, run, gaps).await
    }
    async fn seal(&self, run: RunId, gaps: u64, interrupted: bool) -> NGResult<()> {
        verification::write::seal(self, run, gaps, interrupted).await
    }
    async fn verification(
        &self,
        access: Authority,
        query: Query,
        max_bytes: usize,
    ) -> NGResult<Page> {
        verification::read::page(self, access, query, max_bytes).await
    }
    async fn control_access(&self, access: Authority, address: Address) -> NGResult<Access> {
        let tx = self.snapshot(access).await?;
        let result = access::load(&tx, address).await?;
        tx.commit().await.map_err(StorageError::database)?;
        Ok(result)
    }
    async fn update_access(&self, access: Authority, request: SetAccess) -> NGResult<Access> {
        access::replace(self, access, request).await
    }
    async fn require_isolation(&self, access: Authority, endpoint: SocketAddr) -> NGResult<()> {
        let tx = self.snapshot(access).await?;
        {
            let mut rows=tx.stream_raw(statement("SELECT d.driver_type,c.driver_config
                FROM channel c JOIN driver d ON c.driver_id=d.id
                WHERE d.driver_type IN ('opcua','iec104','iec61850') AND
                (c.status=0 OR EXISTS (SELECT 1 FROM activation_attempt a WHERE a.channel_id=c.id AND a.phase<>'disabled'))",
                [])).await.map_err(StorageError::database)?;
            while let Some(row) = rows.try_next().await.map_err(StorageError::database)? {
                if access.deadline.is_some_and(|end| Instant::now() >= end) {
                    return Err(EngineeringError::Deadline.into());
                }
                let row = Record(row);
                let config: serde_json::Value = row.json("driver_config")?;
                if StationAddress::read(row.tag("driver_type")?, &config).overlaps(endpoint) {
                    return Err(AuthError::Forbidden.into());
                }
            }
        }
        tx.commit().await.map_err(StorageError::database)?;
        Ok(())
    }

    async fn channel_scope(
        &self,
        access: Authority,
        version: DraftVersion,
        isolated: bool,
    ) -> NGResult<ChannelScope> {
        let tx = self.snapshot(access).await?;
        read::check(&tx, access.session.user_id, version).await?;
        let row=required(&tx,"SELECT c.driver_id,h.desired_revision,c.status,
            CASE WHEN c.status=1 AND ? AND h.state='disabled' AND h.desired_revision=h.applied_revision
              AND NOT EXISTS(SELECT 1 FROM activation_attempt a WHERE a.channel_id=c.id AND a.phase<>'disabled')
              THEN c.driver_config END AS configuration, dev.driver_config AS device
            FROM commissioning_draft d JOIN channel c ON c.id=d.channel_id
            JOIN driver f ON f.id=c.driver_id AND f.driver_type=d.protocol
            JOIN channel_configuration h ON h.channel_id=c.id
            LEFT JOIN device dev ON dev.id=d.device_id AND dev.channel_id=c.id
            WHERE d.draft_id=? AND d.state='editing' AND (d.device_id IS NULL OR dev.id IS NOT NULL)",
            [isolated.into(),version.draft_id.to_string().into()]).await?;
        tx.commit().await.map_err(StorageError::database)?;
        Ok(ChannelScope {
            driver_id: row.field("driver_id")?,
            desired: row.field("desired_revision")?,
            enabled: row.field::<i16>("status")? == 0,
            configuration: row
                .field::<Option<String>>("configuration")?
                .as_deref()
                .map(serde_json::from_str)
                .transpose()?,
            device: row
                .field::<Option<String>>("device")?
                .as_deref()
                .map(serde_json::from_str)
                .transpose()?,
        })
    }

    async fn reclaim(&self, startup: bool) -> NGResult<bool> {
        self.inventories.expire()?;
        let reason = if startup {
            Retirement::Startup
        } else {
            Retirement::Expired
        };
        if self.retire(reason).await? {
            return Ok(true);
        }
        verification::compaction::compact(self).await
    }

    async fn create(&self, access: Authority, draft: NewDraft) -> NGResult<DraftVersion> {
        self.submit(access, Mutation::create(draft)?).await
    }

    async fn edit(
        &self,
        access: Authority,
        version: DraftVersion,
        edit: Edit,
    ) -> NGResult<DraftVersion> {
        if let Edit::Abandon(id) = edit {
            let tx = self.snapshot(access).await?;
            read::check(&tx, access.session.user_id, version).await?;
            tx.commit().await.map_err(StorageError::database)?;
            while self.retire(Retirement::Cancel(version, id)).await? {}
            return Ok(version);
        }
        let current = self
            .submit(access, Mutation::edit(self, access, version, edit).await?)
            .await?;
        if current != version {
            self.inventories.discard(version);
        }
        Ok(current)
    }

    async fn draft(&self, access: Authority, draft_id: Uuid) -> NGResult<Draft> {
        let tx = self.snapshot(access).await?;
        let draft = read::one(&tx, access.session.user_id, draft_id).await?;
        tx.commit().await.map_err(StorageError::database)?;
        Ok(draft)
    }

    async fn drafts(
        &self,
        access: Authority,
        list: ng_gateway_domain::domain::commissioning::List,
    ) -> NGResult<ng_gateway_domain::domain::commissioning::DraftPage> {
        let tx = self.snapshot(access).await?;
        let drafts = read::directory(&tx, access.session.user_id, list, now_ms()).await?;
        tx.commit().await.map_err(StorageError::database)?;
        Ok(drafts)
    }

    async fn sources(&self, access: Authority, version: DraftVersion) -> NGResult<Vec<Source>> {
        let tx = self.snapshot(access).await?;
        read::check(&tx, access.session.user_id, version).await?;
        let sources = read::sources(&tx, version.draft_id, self.limits.max_sources).await?;
        tx.commit().await.map_err(StorageError::database)?;
        Ok(sources)
    }

    async fn versions(
        &self,
        access: Authority,
        query: ng_gateway_domain::domain::commissioning::history::Query,
    ) -> NGResult<ng_gateway_domain::domain::commissioning::history::Page> {
        history::versions(self.snapshot(access).await?, query).await
    }

    async fn inventory(
        &self,
        access: Authority,
        request: ng_gateway_domain::domain::commissioning::inventory::Request,
        budget: ByteBudget,
    ) -> NGResult<ng_gateway_domain::domain::commissioning::inventory::Summary> {
        inventory::compare(self, access, request, budget).await
    }

    async fn entries(&self, access: Authority, request: PageRequest) -> NGResult<CandidatePage> {
        let tx = self.snapshot(access).await?;
        read::check(&tx, access.session.user_id, request.version).await?;
        let index =
            self.inventories
                .get(access, request.version, request.source_id, &request.filter)?;
        if let Some(scope) = &index {
            scope.check(&tx).await?;
        }
        candidates::page(tx, request, index).await
    }

    async fn engineering(
        &self,
        access: Authority,
        version: DraftVersion,
        origin: WorksheetOrigin,
        budget: &ByteBudget,
    ) -> NGResult<Option<Stored>> {
        let tx = self.snapshot(access).await?;
        let draft = read::one(&tx, access.session.user_id, version.draft_id).await?;
        if draft.version != version {
            return Err(conflict("the draft moved while opening its sources"));
        }
        let reference = match origin {
            WorksheetOrigin::Draft => draft.engineering,
            WorksheetOrigin::Installed => {
                let (Some(channel), Some(base), None) =
                    (draft.channel_id, draft.base_revision, draft.device_id)
                else {
                    return Err(invalid(
                        "an installed worksheet requires a channel-level base revision",
                    ));
                };
                // Pin all of channel identity, revision, installation and author. Never recover
                // another operator's uncommitted selection or a historical channel by name.
                let prior=required(&tx,
                    "SELECT c.draft_id FROM configuration_change c
                     JOIN configuration_change_channel g ON g.change_id=c.change_id
                     JOIN channel_configuration h ON h.channel_id=g.channel_id AND h.desired_revision>=g.desired
                     JOIN engineering_publication e ON e.channel_id=h.channel_id AND e.desired_revision=h.desired_revision
                     JOIN commissioning_iec61850 w ON w.draft_id=c.draft_id AND w.source_id=e.worksheet_id
                     WHERE g.channel_id=? AND h.desired_revision=? AND c.owner=?
                     ORDER BY g.desired DESC LIMIT 1",
                    [channel.into(),base.into(),access.session.user_id.into()]).await?.id("draft_id")?;
                let base = read::one(&tx, access.session.user_id, prior).await?;
                if base.change_id.is_none() {
                    return Err(conflict("the selected worksheet is not committed"));
                }
                base.engineering
            }
        };
        let Some(reference) = reference else {
            tx.commit().await.map_err(StorageError::database)?;
            return Ok(None);
        };
        let key = reference.source_id.to_string();
        let size:usize=usize::try_from(required(&tx,"SELECT length(CAST(proposal AS BLOB)) bytes FROM commissioning_iec61850 WHERE source_id=?",
            [key.as_str().into()]).await?.field::<i64>("bytes")?)?;
        if size > self.writer.application_byte_limit() {
            return Err(EngineeringError::Capacity("IEC 61850 proposal").into());
        }
        let credit = budget
            .reserve(size.saturating_mul(3))
            .ok_or(EngineeringError::Capacity("stored IEC 61850 selection"))?;
        let request = required(
            &tx,
            "SELECT proposal FROM commissioning_iec61850 WHERE source_id=?",
            [key.into()],
        )
        .await?
        .field::<String>("proposal")?;
        tx.commit().await.map_err(StorageError::database)?;
        if size != request.len()
            || <[u8; 32]>::from(Sha256::digest(request.as_bytes())) != reference.intent
        {
            return Err(EngineeringError::Integrity("stored IEC 61850 proposal identity").into());
        }
        Ok(Some(Stored {
            reference,
            request,
            credit,
        }))
    }

    async fn comparison(
        &self,
        access: Authority,
        query: ng_gateway_domain::domain::commissioning::comparison::Query,
    ) -> NGResult<ng_gateway_domain::domain::commissioning::comparison::Page> {
        comparison::page(self.snapshot(access).await?, access, query).await
    }

    async fn pending_edit(
        &self,
        access: Authority,
        version: DraftVersion,
        budget: &ByteBudget,
    ) -> NGResult<Option<ng_gateway_domain::domain::configuration::edit::Pending>> {
        edits::pending(
            self.snapshot(access).await?,
            access,
            version,
            budget,
            self.writer.application_byte_limit(),
            self.limits.max_source_bytes,
        )
        .await
    }

    async fn prepare(
        &self,
        context: ReviewContext,
        budget: ByteBudget,
        project: Option<Project>,
    ) -> NGResult<Candidate> {
        publication::prepare(self, context, budget, project).await
    }

    async fn stage_review(
        &self,
        access: Authority,
        preview: Preview,
        history_bytes: usize,
    ) -> NGResult<Assessed<Preview>> {
        write::review::persist(self, access, preview, history_bytes).await
    }

    async fn preview(&self, access: Authority, version: DraftVersion) -> NGResult<Preview> {
        let tx = self.snapshot(access).await?;
        read::check(&tx, access.session.user_id, version).await?;
        let result = read::preview(&tx, version).await?;
        tx.commit().await.map_err(StorageError::database)?;
        Ok(result)
    }

    async fn receipt(&self, access: Authority, change_id: ChangeId) -> NGResult<Option<Receipt>> {
        let tx = self.snapshot(access).await?;
        let receipt = read::receipt(&tx, access.session.user_id, change_id).await?;
        tx.commit().await.map_err(StorageError::database)?;
        Ok(receipt)
    }
}
