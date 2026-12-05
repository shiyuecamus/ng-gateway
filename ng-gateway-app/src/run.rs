//! Correlate the SQLite producer watermark with retirement of the remaining process owners.

use chrono::Utc;
use ng_gateway_domain::{error::NGResult, settings::Sqlite};
use ng_gateway_models::lifecycle::{DeliveryDrain, ForwardingWatermark, RunRecord};
use ng_gateway_repository::{installation::SqliteRepository, process_run::RunJournal};
use serde::{Deserialize, Serialize};
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
use std::{
    fs::{self, File, OpenOptions},
    io::{Error as IoError, ErrorKind as StdErrorKind, Read, Result as StdResult, Write},
    path::{Path, PathBuf},
    sync::{Mutex, OnceLock},
    time::Instant,
};
use tempfile::NamedTempFile;
use tokio::time::Instant as TimeInstant;
use uuid::Uuid;

/// The two confirmed outcomes are written only after host runtime destruction.
#[derive(Debug, Copy, Clone, Serialize, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ProcessExit {
    Clean,
    Failed,
}

#[derive(Clone, Copy, Serialize, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub(crate) struct ExitReceipt {
    run_id: Uuid,
    pub(crate) outcome: ProcessExit,
    pub(crate) deliveries: Option<DeliveryDrain>,
}

/// The original installation lease owned by the journal covers atomic terminal publication.
pub(crate) struct InstalledRun {
    journal: RunJournal,
    path: PathBuf,
    pub(crate) id: Uuid,
    pub(crate) previous: Option<RunRecord>,
    pub(crate) previous_exit: Option<ExitReceipt>,
    deliveries: OnceLock<DeliveryDrain>,
    terminal: Mutex<Option<ExitReceipt>>,
}

impl InstalledRun {
    pub(crate) async fn begin(
        db: &SqliteRepository,
        config: &Sqlite,
        deadline: Instant,
        id: Uuid,
    ) -> NGResult<Self> {
        let journal = db.run_journal()?;
        let mut path = fs::canonicalize(config.database_file())?.into_os_string();
        path.push(".last-exit.json");
        let path = PathBuf::from(path);
        let previous = journal
            .begin(id, Utc::now().timestamp_millis(), deadline)
            .await?;
        let previous_exit = match previous {
            Some(prior) => previous_exit(&path, prior.id)?,
            None => None,
        };
        Ok(Self {
            journal,
            path,
            id,
            previous,
            previous_exit,
            deliveries: OnceLock::new(),
            terminal: Mutex::new(None),
        })
    }

    pub(crate) fn accepting_writes(&self) -> bool {
        self.journal.accepting_writes()
    }

    pub(crate) async fn check_responsive(&self, until: TimeInstant) -> StdResult<()> {
        self.journal.check_responsive(until).await
    }

    pub(crate) async fn seal(&self, end: ForwardingWatermark, deadline: Instant) -> NGResult<()> {
        self.journal.seal(self.id, end, deadline).await?;
        Ok(())
    }

    pub(crate) fn record_deliveries(&self, drain: DeliveryDrain) -> StdResult<()> {
        if self.deliveries.get_or_init(|| drain) == &drain {
            Ok(())
        } else {
            Err(IoError::other("conflicting delivery retirement evidence"))
        }
    }

    pub(crate) fn publish_exit(&self, outcome: ProcessExit) -> StdResult<()> {
        let receipt = ExitReceipt {
            run_id: self.id,
            outcome,
            deliveries: self.deliveries.get().copied(),
        };
        let mut terminal = self.terminal.lock().map_err(|_| StdErrorKind::Other)?;
        if let Some(previous) = *terminal {
            return if previous == receipt {
                Ok(())
            } else {
                Err(IoError::other("conflicting process exit receipt"))
            };
        }
        let directory = self.path.parent().ok_or(StdErrorKind::InvalidInput)?;
        let mut staged = NamedTempFile::new_in(directory)?;
        serde_json::to_writer(staged.as_file_mut(), &receipt)?;
        staged.as_file_mut().write_all(b"\n")?;
        staged.as_file().sync_all()?;
        staged.persist(&self.path)?;
        File::open(directory)?.sync_all()?;
        *terminal = Some(receipt);
        Ok(())
    }
}

/// A prior file can confirm only its own run. Missing, torn and unrelated evidence leave
/// that run unconfirmed. Permission and filesystem errors are observable startup failures.
fn previous_exit(path: &Path, previous: Uuid) -> StdResult<Option<ExitReceipt>> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    let file = match options.open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == StdErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.len() > 512 {
        return Ok(None);
    }
    let mut bytes = [0; 513];
    let mut stream = file.take(bytes.len() as u64);
    let mut used = 0;
    while used < bytes.len() {
        let read = stream.read(&mut bytes[used..])?;
        if read == 0 {
            break;
        }
        used += read;
    }
    if used == bytes.len() {
        return Ok(None);
    }
    Ok(serde_json::from_slice::<ExitReceipt>(&bytes[..used])
        .ok()
        .filter(|receipt| receipt.run_id == previous))
}
