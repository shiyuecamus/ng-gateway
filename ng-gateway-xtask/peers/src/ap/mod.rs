//! Stateful, synthetic command endpoints for a fresh Linux network, mount and PID namespace.
use anyhow::{ensure, Context, Result as AnyhowResult};
use rustix::{
    io::Errno,
    mount::{mount, mount_bind, mount_change, MountFlags, MountPropagationFlags},
    process::{geteuid, wait, WaitOptions},
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    env,
    fs::{self, File, Permissions},
    io::{self, Read},
    os::unix::{
        fs::{symlink, PermissionsExt},
        process::ExitStatusExt,
    },
    path::{Path, PathBuf},
    process::{self, Command, ExitCode, Stdio},
    thread,
    time::{Duration, Instant},
};

mod bootstrap;
mod modes;
mod tools;

const BIN: &str = "/run/fixture-tools";
const STATE: &str = "/run/fixture-state.json";
const CONFIG: &str = "/var/lib/ng-gateway/ap";
const OWNER: &str = "/run/ng-gateway-ap";
const RECORD: &str = "/run/ng-gateway-ap/interface-owner";
const SETUP: &str = "ng-gateway-ap-setup.service";
const HOST: &str = "ng-gateway-hostapd.service";
const DNS: &str = "ng-gateway-dnsmasq.service";
const AUTO: &str = "ng-gateway-ap-auto.service";
const SERVICES: [&str; 3] = [SETUP, HOST, DNS];
const STATION: &str = "wlan0";
const DEDICATED: &str = "wlan9";
const VIRTUAL: &str = "wlan0_ap";
const SETUP_SCRIPT: &str = "ap-setup.sh";
const TEARDOWN_SCRIPT: &str = "ap-teardown.sh";
const AUTO_SCRIPT: &str = "ap-auto-provision.sh";
const BOOT_SCRIPT: &str = "init-network.sh";

#[derive(Deserialize, Serialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
enum Suite {
    Bootstrap,
    Mode,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    suite: Suite,
    name: String,
    outside: Namespace,
}

#[derive(Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Namespace {
    network: String,
    mount: String,
    process: String,
}

impl Namespace {
    fn read() -> AnyhowResult<Self> {
        let id = |name: &str| -> AnyhowResult<String> {
            Ok(fs::read_link(Path::new("/proc/self/ns").join(name))?
                .to_str()
                .context("No namespace identity")?
                .to_owned())
        };
        Ok(Self {
            network: id("net")?,
            mount: id("mnt")?,
            process: id("pid")?,
        })
    }
}

fn loopback() -> AnyhowResult<()> {
    let data = fs::read_to_string("/proc/net/dev")?;
    let interfaces = data
        .lines()
        .filter_map(|line| line.split_once(':').map(|(k, _)| k.trim()))
        .collect::<Vec<_>>();
    ensure!(interfaces == ["lo"], "Expected loopback-only network");
    Ok(())
}

fn isolate(external: &Namespace) -> AnyhowResult<Namespace> {
    let inside = Namespace::read()?;
    ensure!(
        process::id() == 1
            && geteuid().is_root()
            && external.network != inside.network
            && external.mount != inside.mount
            && external.process != inside.process,
        "Missing private AP namespace"
    );
    loopback()?;
    let executable = env::current_exe()?.canonicalize()?;
    let awk = Path::new("/usr/bin/awk").canonicalize()?;
    mount_change(
        "/",
        MountPropagationFlags::PRIVATE | MountPropagationFlags::REC,
    )?;
    for path in ["/etc", "/run", "/var/lib"] {
        mount(
            "tmpfs",
            path,
            "tmpfs",
            MountFlags::NODEV | MountFlags::NOSUID,
            c"size=16m,mode=755",
        )?;
    }
    for (name, target) in [
        ("opt", "/opt"),
        ("systemd", "/usr/lib/systemd/system"),
        ("network", "/sys/class/net"),
    ] {
        let source = Path::new("/run").join(name);
        fs::create_dir(&source)?;
        mount_bind(&source, target)?;
        ensure!(
            Path::new(target).read_dir()?.next().is_none(),
            "Unisolated AP path: {target}"
        );
    }
    loopback()?;
    fs::create_dir("/etc/alternatives")?;
    symlink(&awk, "/etc/alternatives/awk")?;
    fs::create_dir(BIN)?;
    for name in [
        "awk", "basename", "bash", "cat", "chmod", "cp", "cut", "dirname", "flock", "grep", "head",
        "install", "mkdir", "mktemp", "od", "readlink", "rm", "rmdir", "sed", "sort", "sync",
        "timeout", "touch", "tr", "wc",
    ] {
        let original = Path::new("/usr/bin").join(name).canonicalize()?;
        ensure!(original.is_file(), "Missing bounded AP utility {name}");
        symlink(original, Path::new(BIN).join(name))?;
    }
    for &name in tools::NAMES {
        let path = Path::new(BIN).join(name);
        symlink(&executable, &path)?;
        ensure!(path.canonicalize()? == executable, "Unbound command peer");
    }
    let services = Path::new("/opt/ng-gateway/systemd");
    fs::create_dir_all(services)?;
    for name in SERVICES.into_iter().chain([AUTO]) {
        fs::copy(Path::new("systemd").join(name), services.join(name))?;
    }
    fs::create_dir_all(CONFIG)?;
    fs::set_permissions(CONFIG, Permissions::from_mode(0o700))?;
    Ok(inside)
}

#[derive(Clone, Copy, Serialize, Deserialize, Eq, PartialEq)]
enum Mode {
    Exclusive,
    Dedicated,
    Concurrent,
}

impl Mode {
    fn name(self) -> &'static str {
        match self {
            Self::Exclusive => "exclusive",
            Self::Dedicated => "dedicated_card",
            Self::Concurrent => "concurrent",
        }
    }
    fn interface(self) -> &'static str {
        match self {
            Self::Exclusive => STATION,
            Self::Dedicated => DEDICATED,
            Self::Concurrent => VIRTUAL,
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
struct Interface {
    phy: u32,
    index: u32,
    wdev: String,
    mac: String,
    role: String,
    physical: bool,
    managed: bool,
    address: Option<String>,
    up: bool,
}

impl Interface {
    fn physical(phy: u32, index: u32, wdev: &str, mac: &str) -> Self {
        Self {
            phy,
            index,
            wdev: wdev.into(),
            mac: mac.into(),
            role: "managed".into(),
            physical: true,
            managed: true,
            address: None,
            up: false,
        }
    }
    fn virtual_ap(sta: &Self) -> Self {
        Self {
            phy: sta.phy,
            index: 30,
            wdev: "0x300".into(),
            mac: sta.mac.clone(),
            role: "AP".into(),
            physical: false,
            managed: false,
            address: None,
            up: false,
        }
    }
}

#[derive(Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct Failures {
    create_before: bool,
    create_unknown: bool,
    delete: bool,
    restore: bool,
    handoff: bool,
    link_up: bool,
    identity: bool,
    phy_delay: bool,
    large_phy: bool,
    fail_unit: Option<String>,
    publish: bool,
    foreign: bool,
    crash: bool,
    intent_stat: bool,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Call {
    tool: String,
    args: Vec<String>,
    target: Option<String>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct State {
    suite: Suite,
    namespace: Namespace,
    interfaces: BTreeMap<String, Interface>,
    radios: BTreeMap<u32, String>,
    enabled: BTreeMap<String, bool>,
    active: BTreeMap<String, bool>,
    calls: Vec<Call>,
    fault: Failures,
}

impl State {
    fn new(suite: Suite) -> AnyhowResult<Self> {
        let interfaces = BTreeMap::from([
            (
                STATION.into(),
                Interface::physical(0, 10, "0x10", "00:11:22:33:44:50"),
            ),
            (
                DEDICATED.into(),
                Interface::physical(9, 19, "0x90", "00:11:22:33:44:90"),
            ),
        ]);
        Ok(Self {
            suite,
            namespace: Namespace::read()?,
            interfaces,
            radios: BTreeMap::new(),
            enabled: BTreeMap::new(),
            active: BTreeMap::new(),
            calls: Vec::new(),
            fault: Failures::default(),
        })
    }

    fn load() -> AnyhowResult<Self> {
        let file = File::open(STATE)?;
        ensure!(
            file.metadata()?.len() <= 1024 * 1024,
            "Oversized AP command record"
        );
        let state: Self = serde_json::from_reader(file.take(1024 * 1024))?;
        ensure!(
            state.namespace == Namespace::read()?
                && state.calls.len() <= 512
                && state.interfaces.len() <= 3,
            "Unowned AP command state"
        );
        Ok(state)
    }

    fn save(&self) -> AnyhowResult<()> {
        let payload = serde_json::to_vec(self)?;
        ensure!(
            payload.len() <= 1024 * 1024 && self.calls.len() <= 512,
            "AP state limit"
        );
        fs::write("/run/fixture-state.pending", payload)?;
        fs::rename("/run/fixture-state.pending", STATE)?;
        Ok(())
    }

    fn mount_radios(&self) -> AnyhowResult<()> {
        for (name, radio) in &self.interfaces {
            let path = Path::new("/sys/class/net").join(name);
            fs::create_dir_all(path.join("phy80211"))?;
            fs::create_dir(path.join("wireless"))?;
            fs::write(path.join("phy80211/name"), format!("phy{}\n", radio.phy))?;
            fs::write(path.join("address"), format!("{}\n", radio.mac))?;
        }
        Ok(())
    }
}

type Environment = BTreeMap<&'static str, String>;

struct Experiment {
    commands: Vec<Value>,
    args: Environment,
    state: State,
    diagnostic: String,
}

impl Experiment {
    fn start(state: State) -> AnyhowResult<Self> {
        state.mount_radios()?;
        Ok(Self {
            commands: Vec::new(),
            args: BTreeMap::new(),
            state,
            diagnostic: String::new(),
        })
    }

    fn invoke(&mut self, script: &str, success: bool) -> AnyhowResult<()> {
        ensure!(self.commands.len() < 3, "Excess invocation");
        self.state.save()?;
        let index = self.commands.len();
        let stdout = format!("step-{index}.stdout");
        let stderr = format!("step-{index}.stderr");
        let limit = match (self.state.suite, index) {
            (Suite::Bootstrap, 0) => "35s",
            (Suite::Bootstrap, _) => "15s",
            (Suite::Mode, _) => "20s",
        };
        // 'timeout' owns only this invocation. Exiting namespace PID 1 also kills any detached descendant.
        let status = Command::new("/usr/bin/timeout")
            .args(["--signal=TERM", "--kill-after=1s", limit, "/usr/bin/bash"])
            .arg(Path::new("scripts/runtime").join(script))
            .env_clear()
            .env("PATH", BIN)
            .env("LC_ALL", "C")
            .env("TMPDIR", "/run")
            .env("RUNTIME_DIRECTORY", OWNER)
            .env("NG_AP_COMMAND_PEER", "1")
            .envs(&self.args)
            .stdin(Stdio::null())
            .stdout(File::create_new(&stdout)?)
            .stderr(File::create_new(&stderr)?)
            .status()?;
        let code = status
            .code()
            .or_else(|| status.signal().map(|signal| -signal))
            .context("Missing script termination")?;
        ensure!(
            !matches!(code, 124..=127) && !Path::new("/run/fixture-error").try_exists()?,
            "AP assertion: unregistered command, missing utility or timeout"
        );
        self.state = State::load()?;
        let bounded = |path: &str| -> AnyhowResult<String> {
            ensure!(
                fs::metadata(path)?.len() <= 1024 * 1024,
                "Excessive AP diagnostics"
            );
            Ok(fs::read_to_string(path)?)
        };
        let out = bounded(&stdout)?;
        let err = bounded(&stderr)?;
        ensure!(
            !out.contains("Password:")
                && !err.contains("Password:")
                && !err.contains("unbound variable")
                && !err.contains("command not found"),
            "AP assertion: script fault or exposed secret"
        );
        self.commands.push(json!({"script":script,"exit_code":code,"calls":self.state.calls.len(),
            "stdout_sha256":hex::encode(Sha256::digest(out.as_bytes())),"stderr_sha256":hex::encode(Sha256::digest(err.as_bytes()))}));
        self.diagnostic = out + &err;
        ensure!(
            (code == 0) == success,
            "AP assertion: {script} step {index}, expected success {success}, got {code}"
        );
        Ok(())
    }

    fn station_untouched(&self) -> AnyhowResult<()> {
        ensure!(
            self.state
                .interfaces
                .get(STATION)
                .is_some_and(|nic| nic.role == "managed")
                && !self
                    .state
                    .calls
                    .iter()
                    .any(|c| c.target.as_deref() == Some(STATION)
                        && (matches!(c.tool.as_str(), "ip" | "nmcli")
                            || c.tool == "iw" && c.args.iter().any(|item| item == "set"))),
            "AP assertion: station mutated"
        );
        Ok(())
    }
}

fn drain() -> AnyhowResult<()> {
    let start = Instant::now();
    loop {
        match wait(WaitOptions::NOHANG) {
            Ok(Some(_)) => continue,
            Err(Errno::CHILD) => return Ok(()),
            Err(Errno::INTR) => continue,
            Err(e) => return Err(e.into()),
            Ok(None) => {
                ensure!(
                    start.elapsed() < Duration::from_secs(1),
                    "AP child remained alive"
                );
                thread::sleep(Duration::from_millis(10));
            }
        }
    }
}

// An assertion failure is recoverable by the outer loop only after successful teardown.
const SCENARIO_FAILURE: u8 = 70;

pub(super) fn run() -> AnyhowResult<ExitCode> {
    let mut data = Vec::new();
    io::stdin().take(4097).read_to_end(&mut data)?;
    ensure!(data.len() <= 4096, "Oversized AP request");
    let request: Request = serde_json::from_slice(&data)?;
    let namespace = isolate(&request.outside)?;
    let observed = match request.suite {
        Suite::Bootstrap => bootstrap::exercise(&request.name),
        Suite::Mode => modes::exercise(&request.name),
    };
    let retired = (|| -> AnyhowResult<()> {
        drain()?;
        loopback()?;
        ensure!(
            Namespace::read()? == namespace,
            "AP namespace changed during operation"
        );
        Ok(())
    })();
    let observed = match (observed, retired) {
        (Ok(value), Ok(())) => value,
        (Err(error), Ok(())) => {
            eprintln!("{error:#}");
            return Ok(ExitCode::from(SCENARIO_FAILURE));
        }
        (Err(error), Err(cleanup)) => {
            return Err(error).context(format!("AP cleanup failed: {cleanup:#}"))
        }
        (Ok(_), Err(cleanup)) => return Err(cleanup),
    };
    println!(
        "{}",
        json!({"suite":request.suite,"name":request.name,"namespace":namespace,"pid":process::id(),
        "interfaces":["lo"],"isolated_mounts":true,"real_user_radio_or_service_actions":false,
        "formal_acceptance":false,"commands":observed.commands})
    );
    Ok(ExitCode::SUCCESS)
}

pub(super) fn command() -> AnyhowResult<ExitCode> {
    loopback()?;
    ensure!(
        fs::read_link("/proc/1/exe")?.canonicalize()? == env::current_exe()?.canonicalize()?
            && env::var_os("PATH").as_deref() == Some(BIN.as_ref()),
        "Invalid AP peer owner"
    );
    let raw = env::args().next().context("Missing peer invocation")?;
    let original = PathBuf::from(raw);
    let name = original
        .file_name()
        .and_then(|s| s.to_str())
        .context("No command name")?;
    let registered = Path::new(BIN).join(name);
    ensure!(
        (original == registered || original == Path::new(name))
            && registered.canonicalize()? == env::current_exe()?.canonicalize()?,
        "Invalid AP command selector"
    );
    let args = env::args().skip(1).collect::<Vec<_>>();
    ensure!(
        args.len() <= 32 && args.iter().all(|s| s.len() <= 4096),
        "AP argument limit"
    );
    match tools::invoke(name, args) {
        Ok(code) => Ok(ExitCode::from(code)),
        Err(error) => {
            File::create_new("/run/fixture-error")?;
            Err(error).context("unregistered peer operation")
        }
    }
}
