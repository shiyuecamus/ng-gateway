//! Test the real maintenance CLI in the explicitly registered private Linux fixture.
#![cfg(target_os = "linux")]
#![forbid(unsafe_code)]
use rustix::{
    fs::{chownat, AtFlags, CWD},
    process::{geteuid, Uid},
};
use serde_json::{json, Value};
use std::{
    env,
    error::Error,
    fs::{self, Permissions},
    io::{self, Write},
    os::unix::{
        fs::{symlink, MetadataExt, PermissionsExt},
        process::CommandExt,
    },
    path::{Path, PathBuf},
    process::{Child, Command, Output, Stdio},
};

type TestResult<T = ()> = Result<T, Box<dyn Error>>;

const ROOT: &str = "/var/lib/ng-gateway";
const LABEL: &str = "/qa/label.json";
const CREDENTIAL: &str = "private-test-credential";
const INSTALL: &str = "9857440d-a652-49be-88e6-490e76498ed6";

fn private(file: &Path, content: impl AsRef<[u8]>) -> TestResult {
    fs::write(file, content)?;
    fs::set_permissions(file, Permissions::from_mode(0o600))?;
    Ok(())
}

fn cli(binary: &Path) -> Command {
    let mut command = Command::new(binary);
    command
        .env_clear()
        .args(["--serial", "fixture-1", "--output", LABEL])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    command
}

fn redacted(output: &Output) {
    for data in [&output.stdout, &output.stderr] {
        let text = String::from_utf8_lossy(data);
        assert!(
            !text.contains(CREDENTIAL)
                && !text.contains("WIFI:")
                && !text.contains("password")
                && !text.contains(&"e".repeat(48))
                && !text.contains("bootstrap_admin"),
            "Secret leaked to process output"
        );
    }
}

/// Emit only a public scenario name, the actual child PID and its wait result.
/// The verifier independently checks these against the traced fork and exec.
fn collected(scenario: &str, child: Child) -> TestResult<Output> {
    let pid = child.id();
    let output = child.wait_with_output()?;
    redacted(&output);
    let code = output.status.code().ok_or("Label process was signalled")?;
    writeln!(
        io::stderr().lock(),
        "{}",
        json!({"scenario":scenario,"pid":pid,"code":code})
    )?;
    Ok(output)
}

fn rejected(scenario: &str, command: &mut Command) -> TestResult {
    let output = collected(scenario, command.spawn()?)?;
    assert!(
        !output.status.success() && output.stdout.is_empty(),
        "Invalid label request accepted"
    );
    Ok(())
}

#[test]
#[ignore = "factory-state.sh runs this case as root only in an isolated Linux namespace with two empty tmpfs mounts"]
fn private_station_cli() -> TestResult {
    assert!(geteuid().is_root());
    let mounts = fs::read_to_string("/proc/self/mountinfo")?;
    for name in [ROOT, "/qa"] {
        let mut lines = mounts
            .lines()
            .filter(|row| row.split_ascii_whitespace().nth(4) == Some(name));
        assert!(
            lines.next().is_some_and(|line| line.contains(" - tmpfs ")) && lines.next().is_none(),
            "Missing private mount"
        );
        assert!(
            fs::read_dir(name)?.next().is_none(),
            "Fixture mount is not empty"
        );
    }
    let binary = PathBuf::from(
        env::var_os("CARGO_BIN_EXE_ng-gateway-device-label").ok_or("Missing current program")?,
    );
    let root = Path::new(ROOT);
    let qa = Path::new("/qa");
    let label = Path::new(LABEL);
    let marker = root.join(".first-boot-done");
    let pending = root.join(".ap-bootstrap-pending");
    let id = root.join("data/ng-gateway.db.identity");
    let admin = id.join("bootstrap-admin.json");
    let identity = id.join("installation.json");
    let ap = root.join("ap");
    let radio = ap.join("hostapd.conf");
    for dir in [root.join("data"), id.clone(), ap.clone()] {
        fs::create_dir(&dir)?;
        fs::set_permissions(&dir, Permissions::from_mode(0o700))?;
    }
    let access = format!(
        "interface=wlan0\nssid=fixture;one\nwpa_passphrase={}\nap_isolate=1\n",
        "e".repeat(48)
    );
    private(
        &ap.join("ap-env"),
        "AP_IFACE=\"wlan0\"\nAP_IP=\"10.47.0.1\"\n",
    )?;
    private(&radio, &access)?;
    private(
        &identity,
        serde_json::to_vec(&json!({"installation_id":INSTALL}))?,
    )?;
    let credentials = |installation: &str| {
        serde_json::to_vec(
            &json!({"installation_id":installation,"username":"admin","password":CREDENTIAL}),
        )
    };
    private(&admin, credentials(INSTALL)?)?;
    rejected("before_boot", &mut cli(&binary))?;
    private(&marker, "done")?;
    private(&pending, "")?;
    rejected("pending_file", &mut cli(&binary))?;
    fs::remove_file(&pending)?;
    symlink("unresolved", &pending)?;
    rejected("pending_link", &mut cli(&binary))?;
    fs::remove_file(&pending)?;
    rejected("unprivileged", cli(&binary).uid(65534))?;
    for (scenario, port) in [
        ("zero_port", "0"),
        ("port_overflow", "65536"),
        ("invalid_port", "invalid"),
    ] {
        rejected(scenario, cli(&binary).args(["--url-port", port]))?;
    }
    rejected("redirected_root", cli(&binary).args(["--root", "/tmp"]))?;
    private(&admin, credentials("9e817f7b-8578-4b97-803c-1481e450f63c")?)?;
    rejected("installation_mismatch", &mut cli(&binary))?;
    private(&admin, credentials(INSTALL)?)?;
    fs::set_permissions(&admin, Permissions::from_mode(0o644))?;
    rejected("public_credentials", &mut cli(&binary))?;
    fs::set_permissions(&admin, Permissions::from_mode(0o600))?;
    chownat(
        CWD,
        &admin,
        Some(Uid::from_raw(65534)),
        None,
        AtFlags::SYMLINK_NOFOLLOW,
    )?;
    rejected("foreign_credentials", &mut cli(&binary))?;
    chownat(
        CWD,
        &admin,
        Some(geteuid()),
        None,
        AtFlags::SYMLINK_NOFOLLOW,
    )?;
    let original = ap.join("copy");
    fs::rename(&radio, &original)?;
    symlink(&original, &radio)?;
    rejected("radio_symlink", &mut cli(&binary))?;
    fs::remove_file(&radio)?;
    fs::hard_link(&original, &radio)?;
    rejected("radio_hardlink", &mut cli(&binary))?;
    fs::remove_file(&radio)?;
    fs::create_dir(&radio)?;
    rejected("radio_directory", &mut cli(&binary))?;
    fs::remove_dir(&radio)?;
    fs::rename(&original, &radio)?;
    fs::set_permissions(qa, Permissions::from_mode(0o755))?;
    rejected("public_destination", &mut cli(&binary))?;
    fs::set_permissions(qa, Permissions::from_mode(0o700))?;
    assert!(qa.read_dir()?.next().is_none());
    let a = cli(&binary).spawn()?;
    let b = cli(&binary).spawn();
    // Wait for both launched children even if one side fails before producing a receipt.
    let first = collected("publish_left", a);
    let second = collected("publish_right", b?);
    let results = [first?, second?];
    assert_eq!(
        results.iter().filter(|out| out.status.success()).count(),
        1,
        "Exactly one publisher must win"
    );
    for result in results {
        if result.status.success() {
            let public: Value = serde_json::from_slice(&result.stdout)?;
            assert!(
                public
                    == json!({"serial":"fixture-1","installation_id":INSTALL,"ssid":"fixture;one"})
            );
        }
    }
    let mode = label.symlink_metadata()?;
    assert!(
        mode.is_file() && mode.uid() == 0 && mode.mode() & 0o7777 == 0o600 && mode.nlink() == 1
    );
    let original = fs::read(label)?;
    let data: Value = serde_json::from_slice(&original)?;
    assert!(
        data["installation_id"] == INSTALL
            && data["management_url"] == "http://10.47.0.1:8978/"
            && data["bootstrap_admin"]["password"] == CREDENTIAL
            && data["wifi_qr"] == format!("WIFI:T:WPA;S:fixture\\;one;P:{};;", "e".repeat(48))
    );
    rejected("already_published", &mut cli(&binary))?;
    assert!(fs::read(label)? == original);
    fs::remove_file(label)?;
    let result = collected(
        "maximum_port",
        cli(&binary).args(["--url-port", "65535"]).spawn()?,
    )?;
    assert!(result.status.success());
    let data: Value = serde_json::from_slice(&fs::read(label)?)?;
    assert!(data["management_url"] == "http://10.47.0.1:65535/");
    fs::remove_file(label)?;
    assert!(qa.read_dir()?.next().is_none());
    Ok(())
}
