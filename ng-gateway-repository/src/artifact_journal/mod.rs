//! Per-installation durable recovery for locally published native artifacts.

use crate::installation::SqliteRepository;
mod files;

use async_trait::async_trait;
use files::{invalid, Inode};
use ng_gateway_domain::{
    error::{storage::StorageError, NGError, NGResult},
    lifecycle::installation::DatabaseOpen,
    ports::artifact_publication::{PendingPublication, PublicationOutcome},
    settings::{CUSTOM_DIR, DRIVER_DIR, PLUGIN_DIR},
};
use ng_gateway_storage::{installation::InstallationLease, SqliteStorage};
use sea_orm::{ConnectionTrait, DatabaseBackend, DatabaseConnection, Statement};
use serde::{Deserialize, Serialize};
use std::{
    io::{Error as IoError, ErrorKind as StdErrorKind, Result as StdResult},
    path::{Path, PathBuf},
    sync::{Arc, OnceLock},
};
use tokio::{
    fs,
    sync::{OwnedRwLockReadGuard, RwLock},
};
use uuid::Uuid;

const JOURNAL: &str = ".ng-gateway-install";

#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Role {
    Driver,
    Plugin,
}

impl Role {
    fn folder(self) -> &'static str {
        match self {
            Self::Driver => DRIVER_DIR,
            Self::Plugin => PLUGIN_DIR,
        }
    }
    fn prefix(self) -> &'static str {
        match self {
            Self::Driver => "ng-driver-",
            Self::Plugin => "ng-plugin-",
        }
    }
    fn lookup(self) -> &'static str {
        match self {
            Self::Driver => "SELECT id,checksum FROM driver WHERE path=? LIMIT 2",
            Self::Plugin => "SELECT id,checksum FROM plugin WHERE path=? LIMIT 2",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Phase {
    Prepared,
    Submitting,
    RolledBack,
    Unconfirmed,
}

#[derive(Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Record {
    format: u8,
    installation: Uuid,
    operation: Uuid,
    role: Role,
    temporary: String,
    target: String,
    digest: String,
    bytes: u64,
    file: Inode,
    parent: Inode,
    phase: Phase,
    writer_operation: Option<Uuid>,
}

struct Journal {
    db: DatabaseConnection,
    installation: Uuid,
    role: Role,
    parent: PathBuf,
    directory: PathBuf,
    inode: Inode,
}

/// Recovery excludes active publication, and an accepted upload retains the installation's original OS lock.
#[derive(Clone)]
pub(crate) struct PublicationAuthority {
    ownership: Arc<RwLock<Option<InstallationLease>>>,
    runtime_root: Arc<OnceLock<PathBuf>>,
}

impl PublicationAuthority {
    pub(crate) fn from_storage(storage: &SqliteStorage) -> NGResult<Self> {
        let lease = if matches!(storage.access(), DatabaseOpen::Run(_)) {
            Some(storage.retain_run_lease()?)
        } else {
            None
        };
        Ok(Self {
            ownership: Arc::new(RwLock::new(lease)),
            runtime_root: Arc::new(OnceLock::new()),
        })
    }

    async fn admit(&self) -> NGResult<OwnedRwLockReadGuard<Option<InstallationLease>>> {
        let guard = Arc::clone(&self.ownership).read_owned().await;
        if guard.is_none() {
            return Err(NGError::ServiceUnavailable);
        }
        Ok(guard)
    }

    pub(crate) async fn retire(&self) -> Option<InstallationLease> {
        self.ownership.write().await.take()
    }
}

struct Pending {
    _owner: OwnedRwLockReadGuard<Option<InstallationLease>>,
    journal: Journal,
    record: Record,
}

async fn installation(db: &DatabaseConnection) -> NGResult<Uuid> {
    let row = db
        .query_one_raw(Statement::from_string(
            DatabaseBackend::Sqlite,
            "SELECT installation_id FROM gateway_boot WHERE name='boot'",
        ))
        .await
        .map_err(StorageError::database)?
        .ok_or_else(|| invalid("missing native catalog installation identity"))?;
    let value = row
        .try_get::<String>("", "installation_id")
        .map_err(StorageError::database)?;
    Uuid::parse_str(&value)
        .map_err(|_| invalid("invalid native catalog installation identity").into())
}

impl Journal {
    async fn open(
        root: &Path,
        db: &DatabaseConnection,
        role: Role,
        create: bool,
    ) -> NGResult<Option<Self>> {
        let role_dir = root.join(role.folder());
        let parent = role_dir.join(CUSTOM_DIR);
        let directory = parent.join(JOURNAL);
        if !create {
            match fs::symlink_metadata(&directory).await {
                Err(cause) if cause.kind() == StdErrorKind::NotFound => return Ok(None),
                Err(cause) => return Err(cause.into()),
                Ok(_) => {}
            }
        }
        files::directory(root, false).await?;
        files::directory(&role_dir, false).await?;
        let inode = files::directory(&parent, false).await?;
        if create {
            files::ensure_private(&directory, &parent).await?;
        } else {
            files::directory(&directory, true).await?;
        }
        Ok(Some(Self {
            db: db.clone(),
            installation: installation(db).await?,
            role,
            parent,
            directory,
            inode,
        }))
    }

    fn path(&self, operation: Uuid) -> PathBuf {
        self.directory.join(format!("{operation}.json"))
    }

    fn validate(&self, operation: Uuid, record: &Record) -> StdResult<()> {
        let target = Path::new(&record.target);
        let extension = target
            .extension()
            .and_then(|value| value.to_str())
            .ok_or_else(|| invalid("invalid native extension"))?;
        let temporary = record
            .temporary
            .strip_prefix(self.role.prefix())
            .and_then(|name| name.strip_suffix(&format!(".{extension}")));
        if record.format != 1
            || record.installation != self.installation
            || record.operation != operation
            || operation.is_nil()
            || record.role != self.role
            || record.parent != self.inode
            || record.bytes == 0
            || record.digest.len() != 64
            || !record
                .digest
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            || !matches!(extension, "so" | "dylib" | "dll")
            || record.target != format!("{operation}.{extension}")
            || temporary.is_none_or(|name| {
                name.is_empty() || !name.bytes().all(|b| b.is_ascii_alphanumeric())
            })
            || record.writer_operation.as_ref().is_some_and(Uuid::is_nil)
            || (record.phase == Phase::Unconfirmed) != record.writer_operation.is_some()
        {
            return Err(invalid(
                "native installation marker identity, ownership or phase differs",
            ));
        }
        Ok(())
    }

    async fn read(&self, operation: Uuid) -> NGResult<Record> {
        if files::directory(&self.parent, false).await? != self.inode {
            return Err(invalid("native upload parent was replaced").into());
        }
        files::directory(&self.directory, true).await?;
        let data = files::marker(&self.path(operation)).await?;
        let record: Record = serde_json::from_slice(&data).map_err(IoError::other)?;
        self.validate(operation, &record)?;
        Ok(record)
    }

    async fn registered(&self, record: &Record) -> NGResult<bool> {
        let relative = Path::new(self.role.folder())
            .join(CUSTOM_DIR)
            .join(&record.target);
        let text = relative
            .to_str()
            .ok_or_else(|| invalid("native installation path is not UTF-8"))?;
        let rows = self
            .db
            .query_all_raw(Statement::from_sql_and_values(
                DatabaseBackend::Sqlite,
                self.role.lookup(),
                [text.into()],
            ))
            .await
            .map_err(StorageError::database)?;
        match rows.as_slice() {
            [] => Ok(false),
            [row]
                if row
                    .try_get::<String>("", "checksum")
                    .map_err(StorageError::database)?
                    == record.digest =>
            {
                Ok(true)
            }
            _ => Err(invalid("native catalog path refers to another or ambiguous identity").into()),
        }
    }

    async fn reconcile(&self, record: &Record, require_registration: bool) -> NGResult<bool> {
        let registered = self.registered(record).await?;
        if require_registration && !registered {
            return Err(invalid("reported native commit lacks the original registration").into());
        }
        if !registered && !matches!(record.phase, Phase::Prepared | Phase::RolledBack) {
            tracing::warn!(operation = %record.operation, writer_operation = ?record.writer_operation,
                "Native publication is unconfirmed; retained the original marker and file");
            return Ok(false);
        }
        let mut matches = Vec::with_capacity(2);
        for (name, final_file) in [(&record.target, true), (&record.temporary, false)] {
            let path = self.parent.join(name);
            match files::artifact(&path, record.bytes, &record.digest).await {
                Ok((inode, links)) if inode == record.file => {
                    matches.push((path, final_file, links))
                }
                Ok(_) => return Err(invalid("native publication inode was replaced").into()),
                Err(error) if error.kind() == StdErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
        }
        if matches
            .iter()
            .any(|(_, _, links)| *links != matches.len() as u64)
            || (registered && !matches.iter().any(|(_, final_file, _)| *final_file))
        {
            return Err(invalid(
                "native publication has external aliases or lost its registered file",
            )
            .into());
        }
        for (path, final_file, _) in matches {
            files::check_entry(&path, record.file).await?;
            if !registered || !final_file {
                fs::remove_file(path).await?;
            }
        }
        files::sync_dir(&self.parent).await?;
        if &self.read(record.operation).await? != record {
            return Err(invalid("native marker changed before retirement").into());
        }
        fs::remove_file(self.path(record.operation)).await?;
        files::sync_dir(&self.directory).await?;
        Ok(true)
    }
}

pub(crate) async fn prepare(
    db: &DatabaseConnection,
    authority: &PublicationAuthority,
    role: Role,
    temporary: &Path,
    target: &Path,
    digest: &str,
) -> NGResult<Box<dyn PendingPublication>> {
    prepare_at(
        authority
            .runtime_root
            .get()
            .ok_or(NGError::ServiceUnavailable)?,
        db,
        authority,
        role,
        temporary,
        target,
        digest,
    )
    .await
}

async fn prepare_at(
    root: &Path,
    db: &DatabaseConnection,
    authority: &PublicationAuthority,
    role: Role,
    temporary: &Path,
    target: &Path,
    digest: &str,
) -> NGResult<Box<dyn PendingPublication>> {
    let owner = authority.admit().await?;
    let journal = Journal::open(root, db, role, true)
        .await?
        .ok_or_else(|| invalid("native journal is absent"))?;
    let validated_name = |path: &Path| -> StdResult<String> {
        let absolute = root.join(path);
        if absolute.parent() != Some(journal.parent.as_path()) {
            return Err(invalid("native intent escapes its installation directory"));
        }
        Ok(absolute
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| invalid("invalid native artifact name"))?
            .to_owned())
    };
    let target_name = validated_name(target)?;
    let temporary_name = validated_name(temporary)?;
    let operation = target
        .file_stem()
        .and_then(|name| name.to_str())
        .and_then(|name| Uuid::parse_str(name).ok())
        .ok_or_else(|| invalid("missing native installation operation id"))?;
    match fs::symlink_metadata(journal.parent.join(&target_name)).await {
        Ok(_) => {
            return Err(IoError::new(
                StdErrorKind::AlreadyExists,
                "native installation target already exists",
            )
            .into())
        }
        Err(error) if error.kind() == StdErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    let bytes = fs::symlink_metadata(journal.parent.join(&temporary_name))
        .await?
        .len();
    let (file, links) =
        files::artifact(&journal.parent.join(&temporary_name), bytes, digest).await?;
    if links != 1 {
        return Err(invalid("native upload is not exclusively owned").into());
    }
    let record = Record {
        format: 1,
        installation: journal.installation,
        operation,
        role,
        temporary: temporary_name,
        target: target_name,
        digest: digest.to_owned(),
        bytes,
        file,
        parent: journal.inode,
        phase: Phase::Prepared,
        writer_operation: None,
    };
    journal.validate(operation, &record)?;
    files::replace_marker(
        &journal.directory,
        &journal.path(operation),
        &serde_json::to_vec(&record).map_err(IoError::other)?,
        true,
    )
    .await?;
    Ok(Box::new(Pending {
        journal,
        record,
        _owner: owner,
    }))
}

impl Pending {
    async fn transition(&mut self, phase: Phase, writer: Option<Uuid>) -> NGResult<()> {
        if self.journal.read(self.record.operation).await? != self.record {
            return Err(invalid("native installation marker was replaced").into());
        }
        self.record.phase = phase;
        self.record.writer_operation = writer;
        files::replace_marker(
            &self.journal.directory,
            &self.journal.path(self.record.operation),
            &serde_json::to_vec(&self.record).map_err(IoError::other)?,
            false,
        )
        .await?;
        Ok(())
    }
}

#[async_trait]
impl PendingPublication for Pending {
    async fn submitting(&mut self) -> NGResult<()> {
        self.transition(Phase::Submitting, None).await
    }
    async fn resolve(mut self: Box<Self>, outcome: PublicationOutcome) -> NGResult<()> {
        match outcome {
            PublicationOutcome::RolledBack => self.transition(Phase::RolledBack, None).await?,
            PublicationOutcome::Unconfirmed { writer_operation } => {
                return self
                    .transition(Phase::Unconfirmed, Some(writer_operation))
                    .await
            }
            PublicationOutcome::Registered => {
                if self.journal.read(self.record.operation).await? != self.record {
                    return Err(
                        invalid("registered native marker changed before confirmation").into(),
                    );
                }
            }
        }
        self.journal
            .reconcile(
                &self.record,
                matches!(outcome, PublicationOutcome::Registered),
            )
            .await?;
        Ok(())
    }
}

/// Reconcile only individually identified intents under each private role directory.
pub(crate) async fn recover(root: &Path, db: &DatabaseConnection) -> NGResult<()> {
    for role in [Role::Driver, Role::Plugin] {
        let Some(journal) = Journal::open(root, db, role, false).await? else {
            continue;
        };
        let mut entries = fs::read_dir(&journal.directory).await?;
        while let Some(entry) = entries.next_entry().await? {
            let file = entry.file_name();
            let Some(operation) = file
                .to_str()
                .and_then(|n| n.strip_suffix(".json"))
                .and_then(|s| Uuid::parse_str(s).ok())
            else {
                continue;
            };
            if file != format!("{operation}.json").as_str() {
                return Err(invalid("noncanonical native installation marker").into());
            }
            let record = journal.read(operation).await?;
            journal.reconcile(&record, false).await?;
        }
    }
    Ok(())
}

impl SqliteRepository {
    /// Recover only this installation's durable publication markers before opening native operations.
    pub async fn recover_native_publications(&self, root: &Path) -> NGResult<()> {
        let guard = self.artifact_authority.ownership.write().await;
        if guard.is_none() {
            return Err(NGError::ServiceUnavailable);
        }
        let root = fs::canonicalize(root).await?;
        if self
            .artifact_authority
            .runtime_root
            .get()
            .is_some_and(|old| old != &root)
        {
            return Err(invalid(
                "native publication authority already belongs to another runtime root",
            )
            .into());
        }
        let result = recover(&root, self.connection()).await;
        if result.is_ok() {
            self.artifact_authority.runtime_root.get_or_init(|| root);
        }
        drop(guard);
        result
    }
}

#[cfg(all(test, unix))]
#[path = "../../tests/unit/artifact_journal.rs"]
mod tests;
