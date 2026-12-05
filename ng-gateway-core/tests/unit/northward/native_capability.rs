//! Borrow real OPC UA public certificate output across the issued C reply.

use super::{installed, mapped_factory, operation, InstalledServices, TestResult};
use crate::capability::native_response::original_response;
use base64::{engine::general_purpose::STANDARD, Engine as _};
use bytes::Bytes;
use ng_gateway_domain::settings::ExtensionStoreSettings;
use ng_gateway_native::{
    factory::FactoryError,
    operation::{LifecycleAction, NativeOperation},
};
use ng_gateway_runtime::admission::ByteBudget;
use ng_gateway_sdk::{
    ffi::{
        abi::{
            NgOperationKey, NG_STATUS_CAPABILITY_UNSUPPORTED, NG_STATUS_CONFIGURATION,
            NG_STATUS_EXPIRED, NG_STATUS_OK, NG_STATUS_RESOURCE_LIMIT, NG_STATUS_RESOURCE_RETIRED,
        },
        northward_instance::NorthwardIdentity,
    },
    northward::opcua_server::{PublicCertificate, CAPABILITY_PUBLIC_CERTIFICATE_BOOT},
    retry::RetryPolicy,
};
use ng_gateway_test_support::sqlite::InstalledSqlite;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    env,
    fs::{self, File, OpenOptions},
    io::{Error as IoError, ErrorKind as StdErrorKind, Read, Result as StdResult, Write},
    iter,
    path::{Path, PathBuf},
    process::{self, Command, Stdio},
    str as std_str,
    sync::Arc,
    time::{Duration, Instant, SystemTime},
};
use tokio::{
    sync::Semaphore,
    task,
    time::{timeout, timeout_at},
};

const CHILD_CASE: &str =
    "northward::extension::tests::native_instance::capability::isolated_certificate_child";
const APP_ID: i32 = 702;
const CERTIFICATE_KEY: &str = "phase01-boot-certificate";
const CERTIFICATE: &str = "pki/plugin/702/own/cert.der";
const PRIVATE_KEY: &str = "pki/plugin/702/private/private.pem";
const CHILD_ARTIFACTS: [&str; 3] = [
    "certificate.der",
    "child-observed.json",
    "sqlite-readback.json",
];

fn workspace() -> StdResult<PathBuf> {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .ok_or_else(|| IoError::from(StdErrorKind::NotFound))?
        .canonicalize()
}

fn canonical_directory(path: &Path) -> TestResult {
    if !path.is_absolute() || !path.is_dir() || path.canonicalize()? != path {
        return Err("expected a canonical absolute directory".into());
    }
    Ok(())
}

fn publish(path: &Path, bytes: &[u8]) -> StdResult<()> {
    OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(path)?
        .write_all(bytes)
}

fn digest(path: &Path) -> StdResult<String> {
    let mut file = File::open(path)?;
    let mut hash = Sha256::new();
    let mut buffer = [0; 16384];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            return Ok(hex::encode(hash.finalize()));
        }
        hash.update(&buffer[..read]);
    }
}

#[derive(Debug, Eq, PartialEq)]
struct FileStamp {
    directory: bool,
    symlink: bool,
    size: u64,
    modified: SystemTime,
}

fn workspace_pki(path: &Path) -> StdResult<Vec<Option<FileStamp>>> {
    [
        "pki",
        "pki/plugin",
        "pki/plugin/702",
        "pki/plugin/702/own/cert.intent",
        CERTIFICATE,
        PRIVATE_KEY,
        "gateway.sqlite",
    ]
    .iter()
    .map(|relative| match fs::symlink_metadata(path.join(relative)) {
        Ok(entry) => Ok(Some(FileStamp {
            directory: entry.is_dir(),
            symlink: entry.is_symlink(),
            size: entry.len(),
            modified: entry.modified()?,
        })),
        Err(error) if error.kind() == StdErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    })
    .collect()
}

#[test]
#[ignore = "requires the same-source OPC UA Server image"]
fn actual_opcua_boot_capability_retains_original_public_certificate() -> TestResult {
    let workspace = workspace()?;
    assert_eq!(env::current_dir()?.canonicalize()?, workspace);
    let image = PathBuf::from(env::var_os("NG_PHASE01_OPCUA_IMAGE").ok_or("missing OPC UA image")?);
    if !image.is_absolute() || !image.is_file() || image.canonicalize()? != image {
        return Err("expected the canonical same-source OPC UA Server image".into());
    }
    let disposable = tempfile::tempdir()?;
    let evidence = match env::var_os("NG_PHASE01_OPCUA_EVIDENCE") {
        Some(path) => PathBuf::from(path),
        None => disposable.path().canonicalize()?,
    };
    canonical_directory(&evidence)?;
    if fs::read_dir(&evidence)?.next().is_some() {
        return Err("expected an empty output directory for the isolated test".into());
    }
    let image_sha = digest(&image)?;
    let original_pki = workspace_pki(&workspace)?;
    let sandbox = tempfile::tempdir_in(&evidence)?;
    let sandbox_path = sandbox.path().canonicalize()?;
    let runtime = sandbox_path.join("runtime");
    let temporary = sandbox_path.join("temp");
    fs::create_dir(&runtime)?;
    fs::create_dir(&temporary)?;
    let executable = env::current_exe()?.canonicalize()?;
    let mut command = Command::new(&executable);
    command
        .args([
            CHILD_CASE,
            "--exact",
            "--ignored",
            "--show-output",
            "--test-threads=1",
        ])
        .current_dir(&runtime)
        .env_clear()
        .env("TMPDIR", &temporary)
        .env("NG_PHASE01_OPCUA_OUTPUT_ROOT", &evidence)
        .env("NG_PHASE01_OPCUA_CHILD_ROOT", &sandbox_path)
        .env("NG_PHASE01_OPCUA_IMAGE", &image)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let argv = iter::once(command.get_program())
        .chain(command.get_args())
        .map(|value| {
            value
                .to_str()
                .map(str::to_owned)
                .ok_or("child argument is not UTF-8")
        })
        .collect::<Result<Vec<_>, _>>()?;
    let guard = json!({"cwd":runtime, "argv":argv, "image":image, "image_sha256":image_sha});
    publish(
        &sandbox_path.join("parent.json"),
        &serde_json::to_vec(&guard)?,
    )?;
    publish(
        &evidence.join("child-launch.json"),
        &serde_json::to_vec(&guard)?,
    )?;
    let child = command.spawn()?;
    let pid = child.id();
    let output = child.wait_with_output()?;
    publish(&evidence.join("child.stdout"), &output.stdout)?;
    publish(&evidence.join("child.stderr"), &output.stderr)?;
    publish(
        &evidence.join("child-terminal.json"),
        &serde_json::to_vec(&json!({
            "pid":pid, "cwd":runtime, "argv":argv, "exit_code":output.status.code(),
            "status":output.status.to_string(), "success":output.status.success(),
        }))?,
    )?;
    for name in CHILD_ARTIFACTS {
        let path = sandbox_path.join(name);
        if path.is_file() {
            publish(&evidence.join(name), &fs::read(path)?)?;
        }
    }
    let found = (|| -> TestResult {
        let log = std_str::from_utf8(&output.stdout)?;
        let passed = format!("test {CHILD_CASE} ... ok");
        if !output.status.success()
            || log.lines().filter(|line| *line == "running 1 test").count() != 1
            || log.lines().filter(|line| *line == passed).count() != 1
            || log
                .lines()
                .filter(|line| line.starts_with("test result: ok. 1 passed; 0 failed; 0 ignored;"))
                .count()
                != 1
        {
            return Err(format!(
                "OPC UA subprocess did not pass the exact case: {}",
                output.status
            )
            .into());
        }
        let observed: Value =
            serde_json::from_slice(&fs::read(evidence.join("child-observed.json"))?)?;
        if observed["cwd"] != guard["cwd"]
            || observed["argv"] != guard["argv"]
            || observed["pid"] != pid
        {
            return Err("actual OPC UA child launch differs from its recorded command".into());
        }
        let der = evidence.join("certificate.der");
        let readback: Value =
            serde_json::from_slice(&fs::read(evidence.join("sqlite-readback.json"))?)?;
        let certificate_sha = digest(&der)?;
        let der_len = der.metadata()?.len();
        if readback["row"]["sha256"] != certificate_sha
            || readback["row"]["bytes"] != der_len
            || readback["app_id"] != APP_ID
            || readback["row_key"] != CERTIFICATE_KEY
            || readback["database_sha256"] != digest(&runtime.join("gateway.sqlite"))?
            || readback["response_credit_after"] != readback["response_credit_before"]
            || readback["response_slots_after"] != 1
            || readback["provider_drained"] != true
            || readback["extension_drained"] != true
        {
            return Err("OPC UA DER, SQLite or reservation readback differs".into());
        }
        let marker = format!(
            "OBSERVED_NATIVE_OPCUA_CAPABILITY\t{image_sha}\t{certificate_sha}\t{der_len}\tboot-before-start\treserved-last-alias-after-stop\tclosed-generation-size-id-payload-and-deadline-refused"
        );
        if log
            .lines()
            .filter(|line| line.starts_with("OBSERVED_NATIVE_OPCUA_CAPABILITY\t"))
            .count()
            != 1
            || !log.lines().any(|line| line == marker)
            || digest(&image)? != image_sha
        {
            return Err("OPC UA business marker or product bytes differ".into());
        }
        Ok(())
    })();
    sandbox.close()?;
    assert!(!sandbox_path.try_exists()?);
    assert_eq!(env::current_dir()?.canonicalize()?, workspace);
    assert_eq!(workspace_pki(&workspace)?, original_pki);
    found?;
    println!("OBSERVED_OPCUA_ISOLATED_CHILD\t{pid}\t{image_sha}\tworkspace-pki-unchanged\tsandbox-retired");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "invoked only by the OPC UA capability fixture parent"]
async fn isolated_certificate_child() -> TestResult {
    let sandbox = PathBuf::from(
        env::var_os("NG_PHASE01_OPCUA_CHILD_ROOT").ok_or("missing private child sandbox")?,
    );
    canonical_directory(&sandbox)?;
    let output = PathBuf::from(
        env::var_os("NG_PHASE01_OPCUA_OUTPUT_ROOT").ok_or("missing parent's private output")?,
    );
    canonical_directory(&output)?;
    let runtime = sandbox.join("runtime");
    if sandbox.parent() != Some(output.as_path())
        || env::current_dir()?.canonicalize()? != runtime
        || env::temp_dir() != sandbox.join("temp")
        || fs::read_dir(&runtime)?.next().is_some()
    {
        return Err("OPC UA child requires its untouched private runtime".into());
    }
    let path = PathBuf::from(env::var_os("NG_PHASE01_OPCUA_IMAGE").ok_or("missing OPC UA image")?);
    if !path.is_absolute() || !path.is_file() || path.canonicalize()? != path {
        return Err("expected the canonical same-source OPC UA Server image".into());
    }
    let guard: Value = serde_json::from_slice(&fs::read(sandbox.join("parent.json"))?)?;
    let cwd = env::current_dir()?;
    let argv: Vec<_> = env::args().collect();
    assert_eq!(guard["cwd"], json!(cwd));
    assert_eq!(guard["argv"], json!(argv));
    assert_eq!(guard["image"], json!(path));
    assert_eq!(guard["image_sha256"], digest(&path)?);
    publish(
        &sandbox.join("child-observed.json"),
        &serde_json::to_vec(&json!({"cwd":cwd, "argv":argv, "pid":process::id()}))?,
    )?;
    let database = runtime.join("gateway.sqlite");
    let repository = InstalledSqlite::open_at(&database).await?;
    let original = ByteBudget::try_new(128 * 1024 * 1024)?;
    let (factory, provider, checksum, images) = mapped_factory(&path, &original).await?;
    let config = serde_json::json!({
        "bind_addr": "127.0.0.1:4840",
        "advertised_endpoints": ["opc.tcp://127.0.0.1:4840/"],
        "application_uri": "urn:ng-gateway:phase01-native-certificate",
        "product_uri": "urn:ng-gateway:phase01",
        "namespace_uri": "urn:ng-gateway:phase01:namespace",
    });
    let conversion = factory.start_configuration(operation(1), &config)?;
    let converted = timeout(Duration::from_secs(10), conversion.outcome()).await?;
    assert_eq!(converted.status, NG_STATUS_OK, "{converted:?}");
    let configuration = converted
        .object
        .ok_or("missing actual OPC UA configuration")?;
    drop(conversion);
    let InstalledServices {
        services,
        io,
        extension,
        mut pending,
    } = installed(
        repository.app_extensions(),
        APP_ID,
        "opcua-server",
        &original,
        ExtensionStoreSettings::default(),
    )
    .await?;
    let construction = factory.create_northward_instance(
        operation(2),
        configuration,
        &NorthwardIdentity {
            app_name: "native-opcua-certificate",
            retry_policy: RetryPolicy::default(),
        },
        services,
    )?;
    let created = timeout(Duration::from_secs(15), construction.outcome()).await?;
    assert_eq!(created.status, NG_STATUS_OK, "{created:?}");
    let instance = created.object.ok_or("missing actual OPC UA instance")?;
    drop(construction);
    factory.retire()?;
    assert!(!provider.drained());
    assert!(!io.conn_state.latest.load().phase.is_connected());
    assert!(pending.try_recv().is_err());

    let observation = ByteBudget::try_new(4 * 1024 * 1024)?;
    let baseline = observation.used_bytes();
    let count = Arc::new(Semaphore::new(1));
    let deadline = || Instant::now() + Duration::from_secs(5);
    for (id, generation, name, input, response_limit, expected) in [
        (
            3,
            2,
            CAPABILITY_PUBLIC_CERTIFICATE_BOOT,
            b"null".as_slice(),
            32 * 1024,
            NG_STATUS_RESOURCE_RETIRED,
        ),
        (
            4,
            1,
            "ng:northward:opcua-server:unknown:boot",
            b"null".as_slice(),
            32 * 1024,
            NG_STATUS_CAPABILITY_UNSUPPORTED,
        ),
        (
            5,
            1,
            CAPABILITY_PUBLIC_CERTIFICATE_BOOT,
            b"null ".as_slice(),
            32 * 1024,
            NG_STATUS_RESOURCE_LIMIT,
        ),
        (
            6,
            1,
            CAPABILITY_PUBLIC_CERTIFICATE_BOOT,
            b"true".as_slice(),
            32 * 1024,
            NG_STATUS_CONFIGURATION,
        ),
        (
            7,
            1,
            CAPABILITY_PUBLIC_CERTIFICATE_BOOT,
            b"null".as_slice(),
            256,
            NG_STATUS_RESOURCE_LIMIT,
        ),
    ] {
        let context = original_response(
            &observation,
            &count,
            input.len(),
            response_limit,
            deadline(),
        )
        .await?;
        let refused = NativeOperation::invoke_capability(
            &instance,
            NgOperationKey { id, generation },
            name,
            Bytes::from_static(input),
            context,
        )
        .await;
        assert!(matches!(refused, Err(FactoryError::Status(code)) if code == expected));
        timeout(Duration::from_secs(3), async {
            while count.available_permits() != 1 || observation.used_bytes() != baseline {
                task::yield_now().await;
            }
        })
        .await?;
    }
    let expired = original_response(&observation, &count, 4, 32 * 1024, Instant::now()).await?;
    assert!(matches!(
        NativeOperation::invoke_capability(
            &instance,
            operation(8),
            CAPABILITY_PUBLIC_CERTIFICATE_BOOT,
            Bytes::from_static(b"null"),
            expired
        )
        .await,
        Err(FactoryError::Status(NG_STATUS_EXPIRED))
    ));
    let context = original_response(&observation, &count, 4, 32 * 1024, deadline()).await?;
    let reply = NativeOperation::invoke_capability(
        &instance,
        operation(9),
        CAPABILITY_PUBLIC_CERTIFICATE_BOOT,
        Bytes::from_static(b"null"),
        context,
    )
    .await?;
    let bytes = Bytes::from(reply);
    let last_alias = bytes.clone();
    drop(bytes);
    assert_eq!(count.available_permits(), 0);
    assert!(!io.conn_state.latest.load().phase.is_connected());
    let certificate: PublicCertificate = serde_json::from_slice(&last_alias)?;
    let der = STANDARD.decode(&certificate.der_base64)?;
    let installed_der = fs::read(runtime.join(CERTIFICATE))?;
    assert_eq!(der, installed_der);
    assert_eq!(hex::encode(Sha256::digest(&der)), certificate.sha256_hex);
    publish(&sandbox.join("certificate.der"), &der)?;
    let extension_client = extension.client(APP_ID);
    assert_eq!(extension_client.len().await?, 0);
    let certificate_row = json!({"sha256":certificate.sha256_hex, "bytes":der.len()});
    extension_client
        .set_raw(CERTIFICATE_KEY, certificate_row.clone())
        .await?;
    drop(extension_client);

    // SAFETY: The fixture retains the exact original component through its joined retirement.
    let stop = unsafe {
        NativeOperation::northward_lifecycle(instance.clone(), operation(10), LifecycleAction::Stop)
    }?;
    let stopped = timeout(Duration::from_secs(10), stop.outcome()).await?;
    assert_eq!(stopped.status, NG_STATUS_OK, "{stopped:?}");
    drop(stop);
    let other = Arc::new(Semaphore::new(1));
    let context = original_response(&observation, &other, 4, 32 * 1024, deadline()).await?;
    assert!(matches!(
        NativeOperation::invoke_capability(
            &instance,
            operation(11),
            CAPABILITY_PUBLIC_CERTIFICATE_BOOT,
            Bytes::from_static(b"null"),
            context
        )
        .await,
        Err(FactoryError::Status(NG_STATUS_RESOURCE_RETIRED))
    ));
    drop(instance);
    let deadline = Instant::now() + Duration::from_secs(3);
    images.retire_log_producers(deadline.into()).await?;
    timeout_at(deadline.into(), async {
        while !provider.drained() {
            task::yield_now().await;
        }
    })
    .await?;
    assert_eq!(count.available_permits(), 0);
    assert_eq!(
        serde_json::from_slice::<PublicCertificate>(&last_alias)?.sha256_hex,
        certificate.sha256_hex
    );
    drop(last_alias);
    timeout(Duration::from_secs(3), async {
        while count.available_permits() != 1 || observation.used_bytes() != baseline {
            task::yield_now().await;
        }
    })
    .await?;
    extension.shutdown().await?;
    let quota = extension.quota_snapshot();
    let extension_drained =
        !quota.accepting && quota.pending.used.0 == 0 && quota.bytes.used.0 == 0;
    assert!(extension_drained);
    repository.close().await?;
    let reopened = InstalledSqlite::open_at(&database).await?;
    let extensions = reopened.app_extensions();
    let stored = extensions
        .get_many(APP_ID, &[CERTIFICATE_KEY], 1, 4096)
        .await?;
    assert_eq!(stored.get(CERTIFICATE_KEY), Some(&certificate_row));
    assert_eq!(extensions.count(APP_ID).await?, 1);
    reopened.close().await?;
    publish(
        &sandbox.join("sqlite-readback.json"),
        &serde_json::to_vec(&json!({
            "database_sha256":digest(&database)?, "schema":"app_ext", "app_id":APP_ID,
            "row_key":CERTIFICATE_KEY, "row":stored[CERTIFICATE_KEY],
            "response_credit_before":baseline, "response_credit_after":observation.used_bytes(),
            "response_slots_after":count.available_permits(), "provider_drained":provider.drained(),
            "extension_drained":extension_drained,
        }))?,
    )?;
    println!("OBSERVED_NATIVE_OPCUA_CAPABILITY\t{checksum}\t{}\t{}\tboot-before-start\treserved-last-alias-after-stop\tclosed-generation-size-id-payload-and-deadline-refused", certificate.sha256_hex, der.len());
    Ok(())
}
