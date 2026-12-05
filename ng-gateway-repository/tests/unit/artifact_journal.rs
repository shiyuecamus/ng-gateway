use super::*;
use ng_gateway_domain::{
    domain::driver::NewDriver,
    enums::common::{OsArch, OsType, SourceType},
};
use ng_gateway_runtime::{
    admission::{ByteBudget, ByteLease, DataLease},
    allocation::Shared,
};
use ng_gateway_sdk::sdk;
use ng_gateway_test_support::sqlite::InstalledSqlite;
use sea_orm::Database;
use sha2::{Digest, Sha256};
use std::{
    error::Error as StdError,
    fs::Permissions,
    os::unix::fs::{self as unix_fs, PermissionsExt},
};
use tempfile::TempDir;

const IMAGE: &[u8] = b"exclusive native artifact bytes";
type TestResult = Result<(), Box<dyn StdError>>;

struct Fixture {
    root: TempDir,
    database: InstalledSqlite,
    db: DatabaseConnection,
    folder: PathBuf,
    digest: String,
}

impl Fixture {
    async fn new() -> Result<Self, Box<dyn StdError>> {
        let root = tempfile::tempdir()?;
        let database = InstalledSqlite::new().await?;
        let db = Database::connect(database.url()).await?;
        let folder = root.path().join(DRIVER_DIR).join(CUSTOM_DIR);
        fs::create_dir_all(&folder).await?;
        let digest = hex::encode(Sha256::digest(IMAGE));
        Ok(Self {
            root,
            database,
            db,
            folder,
            digest,
        })
    }

    async fn prepared(
        &self,
    ) -> Result<(Box<dyn PendingPublication>, Uuid, PathBuf, PathBuf), Box<dyn StdError>> {
        let op = Uuid::new_v4();
        let temporary = self.folder.join(format!("ng-driver-{}.so", op.simple()));
        let target = self.folder.join(format!("{op}.so"));
        fs::write(&temporary, IMAGE).await?;
        fs::set_permissions(&temporary, Permissions::from_mode(0o600)).await?;
        let owner = self.database.open_repository().await?;
        let lease = owner.retain_run_lease()?;
        owner.close().await?;
        let authority = PublicationAuthority {
            ownership: Arc::new(RwLock::new(Some(lease))),
            runtime_root: Arc::new(OnceLock::new()),
        };
        let pending = prepare_at(
            self.root.path(),
            &self.db,
            &authority,
            Role::Driver,
            &temporary,
            &target,
            &self.digest,
        )
        .await?;
        Ok((pending, op, temporary, target))
    }

    fn marker(&self, op: Uuid) -> PathBuf {
        self.folder.join(JOURNAL).join(format!("{op}.json"))
    }
}

#[tokio::test]
async fn interrupted_publications_reconcile_only_after_a_provable_outcome() -> TestResult {
    let f = Fixture::new().await?;
    let unrelated = f.folder.join(format!("{}.so", Uuid::new_v4()));
    fs::write(&unrelated, b"operator file").await?;
    for published in [false, true] {
        let (lost, op, tmp, target) = f.prepared().await?;
        if published {
            fs::rename(&tmp, &target).await?;
        }
        drop(lost);
        // Reopen the database and marker just as a new installation owner does.
        let next = f.database.open_repository().await?;
        next.recover_native_publications(f.root.path()).await?;
        assert!(!tmp.exists() && !target.exists() && !f.marker(op).exists());
        next.close().await?;
    }
    let (mut lost, op, tmp, target) = f.prepared().await?;
    fs::rename(&tmp, &target).await?;
    lost.submitting().await?;
    let writer_operation = Uuid::new_v4();
    lost.resolve(PublicationOutcome::Unconfirmed { writer_operation })
        .await?;
    let next = f.database.open_repository().await?;
    next.recover_native_publications(f.root.path()).await?;
    let stored: Record = serde_json::from_slice(&files::marker(&f.marker(op)).await?)?;
    assert_eq!(stored.writer_operation, Some(writer_operation));
    assert!(target.is_file());
    let original = ByteBudget::try_new(4 * 1024 * 1024)?;
    let receiving = Shared::try_new(&original, || {
        DataLease::from(ByteLease::new(original.clone()))
    })?;
    let registered = next
        .driver_registrations()
        .register(
            NewDriver {
                name: "recovery".into(),
                description: None,
                driver_type: "recovery".into(),
                source: SourceType::Custom,
                version: "1".into(),
                boot_contract: "boot".into(),
                sdk_version: sdk::SDK_VERSION.into(),
                os_type: OsType::Linux,
                os_arch: OsArch::Arm64,
                size: IMAGE.len() as i64,
                path: Path::new(DRIVER_DIR)
                    .join(CUSTOM_DIR)
                    .join(&stored.target)
                    .to_string_lossy()
                    .into_owned(),
                checksum: f.digest.clone(),
                metadata: serde_json::json!({}),
            },
            &receiving,
        )
        .await?;
    let id = registered.id;
    next.close().await?;
    drop(next);
    let final_owner = f.database.open_repository().await?;
    final_owner
        .recover_native_publications(f.root.path())
        .await?;
    assert!(!f.marker(op).exists());
    assert_eq!(fs::read(&target).await?, IMAGE);
    assert!(id > 0);
    assert_eq!(fs::read(unrelated).await?, b"operator file");
    final_owner.close().await?;
    Ok(())
}

#[tokio::test]
async fn unsafe_marker_or_artifact_paths_never_retire_other_files() -> TestResult {
    let f = Fixture::new().await?;
    let (lost, op, tmp, target) = f.prepared().await?;
    drop(lost);
    fs::rename(&tmp, &target).await?;
    let marker = f.marker(op);
    let bytes = fs::read(&marker).await?;
    let outside = f.root.path().join("unrelated");
    fs::write(&outside, IMAGE).await?;
    fs::set_permissions(&outside, Permissions::from_mode(0o600)).await?;
    let mut invalid: Record = serde_json::from_slice(&bytes)?;
    invalid.target = "../../unrelated".into();
    fs::write(&marker, serde_json::to_vec(&invalid)?).await?;
    assert!(recover(f.root.path(), &f.db).await.is_err());
    fs::write(&marker, &bytes).await?;
    fs::set_permissions(&marker, Permissions::from_mode(0o644)).await?;
    assert!(recover(f.root.path(), &f.db).await.is_err());
    fs::set_permissions(&marker, Permissions::from_mode(0o600)).await?;
    let alias = f.folder.join("external-link");
    fs::hard_link(&target, &alias).await?;
    assert!(recover(f.root.path(), &f.db).await.is_err());
    fs::remove_file(alias).await?;
    fs::rename(&target, &tmp).await?;
    unix_fs::symlink(&outside, &target)?;
    assert!(recover(f.root.path(), &f.db).await.is_err());
    assert_eq!(fs::read(outside).await?, IMAGE);
    assert!(marker.is_file() && tmp.is_file());
    Ok(())
}
