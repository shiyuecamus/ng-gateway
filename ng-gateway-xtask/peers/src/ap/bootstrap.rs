//! Preserve the distinction between identity discovery, publication and service activation.
use super::{
    Experiment, Mode, State, Suite, AUTO, BOOT_SCRIPT, CONFIG, DEDICATED, DNS, HOST, OWNER, RECORD,
    SERVICES, SETUP, STATION, VIRTUAL,
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use std::{
    collections::BTreeMap,
    fs::{self, Permissions},
    os::unix::fs::{symlink, MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
};

const NAMES: [&str; 3] = ["ap-env", "hostapd.conf", "dnsmasq-ap.conf"];
const INTENT: &str = ".ap-config.intent";
const RULE: &str = "/etc/NetworkManager/conf.d/90-ng-gateway-ap-unmanaged.conf";
const POLICY: &str = "FOREIGN-POLICY=preserve\n";
const COMMON: &str = "\t\t* #{ managed } <= 1, #{ AP } <= 1, total <= 2, #channels <= 1";

fn phy(roles: &[&str], combination: Option<&str>) -> String {
    let mut info = String::from("Wiphy fixture\n\tSupported interface modes:\n");
    for role in roles {
        info.push_str(&format!("\t\t* {role}\n"));
    }
    if let Some(combination) = combination {
        info.push_str(&format!("\tvalid interface combinations:\n{combination}\n"));
    } else {
        info.push_str("\tinterface combinations are not supported\n");
    }
    info.push_str("\tFrequencies:\n\t\t* 5745.0 MHz [149] (20.0 dBm)\n");
    info
}

fn radio_state(name: &str) -> AnyhowResult<State> {
    let mut state = State::new(Suite::Bootstrap)?;
    if name == "no-wireless" {
        state.interfaces.clear();
        return Ok(state);
    }
    let roles = &["managed", "AP"];
    let station=match name{
        "fresh-dedicated"|"retained-dedicated"=>phy(&["managed"],None),
        "no-ap-role"=>phy(&["managed","AP/VLAN"],None),
        "retained-concurrent"|"no-combinations"|"private-secrets"=>phy(roles,None),
        "split-combinations"=>phy(roles,Some("\t\t* #{ managed } <= 1, total <= 1, #channels <= 1\n\t\t* #{ AP } <= 1, total <= 1, #channels <= 1")),
        "shared-one-slot"=>phy(roles,Some("\t\t* #{ managed, AP } <= 1, total <= 2, #channels <= 1")),
        "shared-two-slot"=>phy(roles,Some("\t\t* #{ managed, AP } <= 2, total <= 2, #channels <= 1")),
        "ap-vlan-only"=>phy(roles,Some("\t\t* #{ managed } <= 1, #{ AP/VLAN } <= 1, total <= 2, #channels <= 1")),
        "multiline-combinations"=>phy(roles,Some("\t\t* #{ managed } <= 1, #{ AP } <= 1,\n\t\t  total <= 2, #channels <= 1")),
        _=>phy(roles,Some(COMMON)),
    };
    state.radios.insert(0, station);
    if matches!(
        name,
        "no-combinations"
            | "split-combinations"
            | "shared-one-slot"
            | "ap-vlan-only"
            | "fresh-concurrent"
            | "private-secrets"
            | "no-ap-role"
    ) {
        state.interfaces.remove(DEDICATED);
    } else {
        state.radios.insert(9, phy(roles, None));
    }
    if name == "same-phy-dedicated" {
        state
            .interfaces
            .get_mut(DEDICATED)
            .context("Missing dedicated interface")?
            .phy = 0;
    }
    if matches!(name, "degraded-owner" | "active-retained-owner") {
        state
            .interfaces
            .get_mut(STATION)
            .context("No station")?
            .role = "AP".into();
    }
    if name == "active-retained-owner" {
        state.active = SERVICES.into_iter().map(|key| (key.into(), true)).collect();
    }
    if name == "stale-auto" {
        state.enabled.insert(AUTO.into(), true);
    }
    state.fault.create_before = name == "retained-concurrent";
    state.fault.large_phy = name == "large-phy";
    state.fault.phy_delay = name == "native-phy-timeout";
    state.fault.intent_stat = name == "intent-stat-failed";
    state.fault.publish = matches!(name, "publish-rollback" | "foreign-publish");
    state.fault.foreign = name == "foreign-publish";
    state.fault.crash = name == "crash-publish";
    state.fault.delete = name == "cleanup-failed";
    state.fault.fail_unit = match name {
        "setup-failed" => Some(SETUP),
        "hostapd-failed" | "cleanup-failed" => Some(HOST),
        "dnsmasq-failed" => Some(DNS),
        _ => None,
    }
    .map(str::to_owned);
    Ok(state)
}

fn retained(name: &str) -> Option<Mode> {
    match name {
        "retained-exclusive"
        | "legacy-exclusive"
        | "publish-rollback"
        | "foreign-publish"
        | "crash-publish"
        | "running-force-refused"
        | "active-retained-owner"
        | "degraded-owner" => Some(Mode::Exclusive),
        "retained-dedicated" | "same-phy-dedicated" => Some(Mode::Dedicated),
        "retained-concurrent"
        | "retained-interface-drift"
        | "owner-generation-mismatch"
        | "owner-pending"
        | "invalid-mode"
        | "invalid-identity"
        | "malformed-env"
        | "oversized-env"
        | "partial-retained"
        | "pending-intent" => Some(Mode::Concurrent),
        _ => None,
    }
}

struct Original {
    inode: u64,
    bytes: Vec<u8>,
}
type Generation = BTreeMap<&'static str, Original>;

impl Original {
    fn check(&self, path: &Path) -> AnyhowResult<()> {
        let info = path.symlink_metadata()?;
        ensure!(
            info.is_file() && info.ino() == self.inode && fs::read(path)? == self.bytes,
            "AP assertion: replaced configuration at {}",
            path.display()
        );
        Ok(())
    }
}

fn configure(case: &str) -> AnyhowResult<Generation> {
    let mut before = Generation::new();
    let root = Path::new(CONFIG);
    if let Some(mode) = retained(case) {
        let iface = mode.interface();
        let mut env=format!("AP_IFACE=\"{iface}\"\nSTA_IFACE=\"wlan0\"\nUPLINK_IFACE=\"eth9\"\nAP_MODE=\"{}\"\nAP_EXCLUSIVE=\"{}\"\nAP_IP=\"192.0.2.1\"\nAP_PREFIX=\"24\"\nAP_DHCP_START=\"192.0.2.10\"\nAP_DHCP_END=\"192.0.2.99\"\n",mode.name(),mode==Mode::Exclusive);
        let host=format!("interface={iface}\nssid=test-only-retained\nwpa_passphrase=test-only-password\nhw_mode=a\nchannel=149\n");
        let mut dns = format!("interface={iface}\ndhcp-range=192.0.2.10,192.0.2.99,12h\n");
        match case {
            "legacy-exclusive" => {
                env = env
                    .replace("AP_MODE=\"exclusive\"\n", "")
                    .replace("AP_EXCLUSIVE=\"true\"", "AP_EXCLUSIVE=TrUe")
            }
            "retained-interface-drift" => dns = dns.replace(VIRTUAL, DEDICATED),
            "invalid-mode" => env = env.replace("AP_MODE=\"concurrent\"", "AP_MODE=\"invalid\""),
            "invalid-identity" => env = env.replace(VIRTUAL, "$(touch /etc/unexpected-execution)"),
            "malformed-env" => env.push_str("AP_MODE=\"unterminated\n"),
            "oversized-env" => env.push_str(&format!("#{}\n", "x".repeat(70_000))),
            _ => {}
        }
        for (file, text) in NAMES.into_iter().zip([env, host, dns]) {
            if file == "hostapd.conf" && case == "partial-retained" {
                continue;
            }
            let path = root.join(file);
            fs::write(&path, &text)?;
            fs::set_permissions(&path, Permissions::from_mode(0o600))?;
            before.insert(
                file,
                Original {
                    inode: path.symlink_metadata()?.ino(),
                    bytes: text.into_bytes(),
                },
            );
        }
    }
    if case == "pending-intent" {
        fs::write(root.join(INTENT), "OTHER-UNRESOLVED\n")?;
    }
    if matches!(case, "foreign-NM-rule" | "symlink-NM-rule") {
        fs::create_dir_all(Path::new(RULE).parent().context("No policy directory")?)?;
        if case == "foreign-NM-rule" {
            fs::write(RULE, POLICY)?;
        } else {
            fs::write("/etc/foreign-policy", POLICY)?;
            symlink("/etc/foreign-policy", RULE)?;
        }
    }
    if matches!(
        case,
        "active-retained-owner"
            | "owner-generation-mismatch"
            | "owner-pending"
            | "degraded-owner"
            | "running-force-refused"
    ) {
        fs::create_dir(OWNER)?;
        fs::set_permissions(OWNER, Permissions::from_mode(0o700))?;
        fs::write(
            RECORD,
            if case == "owner-pending" {
                "NGAP01 pending concurrent wlan0_ap wlan0 0 0 pending\n"
            } else {
                "NGAP01 owned exclusive wlan0 wlan0 0 10 0x10\n"
            },
        )?;
    }
    Ok(before)
}

fn intact(before: &Generation) -> AnyhowResult<()> {
    for (file, expected) in before {
        expected.check(&Path::new(CONFIG).join(file))?;
    }
    Ok(())
}

fn stage() -> AnyhowResult<PathBuf> {
    let stages = fs::read_dir(CONFIG)?
        .collect::<Result<Vec<_>, _>>()?
        .into_iter()
        .filter(|e| {
            e.file_name()
                .as_encoded_bytes()
                .starts_with(b".ap-bootstrap.")
        })
        .collect::<Vec<_>>();
    let [entry] = stages.as_slice() else {
        anyhow::bail!("AP assertion: expected one preserved stage")
    };
    ensure!(
        entry.file_type()?.is_dir(),
        "AP assertion: stage is not a directory"
    );
    Ok(entry.path())
}

fn verify_ready(
    trial: &Experiment,
    name: &str,
    before: &Generation,
    mode: Mode,
) -> AnyhowResult<()> {
    let exclusive = mode == Mode::Exclusive;
    let enabled = &trial.state.enabled;
    ensure!(
        enabled.get(AUTO) == Some(&exclusive)
            && SERVICES
                .iter()
                .all(|unit| enabled.get(*unit) == Some(&!exclusive)),
        "AP assertion: incorrect activation policy"
    );
    if name == "active-retained-owner" {
        ensure!(
            !trial.state.calls.iter().any(|c| c.tool == "systemctl"
                && matches!(
                    c.args.first().map(String::as_str),
                    Some("start" | "restart" | "stop")
                )),
            "AP assertion: a running service was changed"
        );
    }
    if !before.is_empty() {
        intact(before)?;
    } else {
        let base = Path::new(CONFIG);
        ensure!(
            fs::read_to_string(base.join("ap-env"))?
                .lines()
                .any(|s| s == format!("AP_MODE=\"{}\"", mode.name())),
            "AP assertion: incorrect selected mode"
        );
        for file in NAMES {
            let info = base.join(file).symlink_metadata()?;
            ensure!(
                info.is_file() && info.permissions().mode() & 0o777 == 0o600,
                "AP assertion: public configuration"
            );
        }
        let text = fs::read_to_string(base.join("hostapd.conf"))?;
        ensure!(
            text.lines().any(|s| s == "ap_isolate=1"),
            "AP assertion: AP isolation missing"
        );
        let mut keys = text
            .lines()
            .filter_map(|l| l.strip_prefix("wpa_passphrase="));
        let key = keys.next().context("Missing wireless key")?;
        ensure!(
            keys.next().is_none()
                && key.len() == 48
                && key
                    .bytes()
                    .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
                && !trial.diagnostic.contains(key),
            "AP assertion: invalid or disclosed wireless key"
        );
    }
    ensure!(
        Path::new(RULE).try_exists()? == (mode == Mode::Concurrent)
            && (mode != Mode::Concurrent
                || fs::read_to_string(RULE)?.contains("interface-name:=wlan0_ap;")),
        "AP assertion: unexpected NM ownership"
    );
    Ok(())
}

enum Expected {
    Ready(Mode),
    Wired,
    NoChange,
    Rollback,
    Interrupted,
    UnownedRule,
    OrphanedStage,
    ServiceFailure,
}

impl Expected {
    fn for_case(name: &str) -> AnyhowResult<Self> {
        Ok(match name {
            "no-wireless" | "no-ap-role" => Self::Wired,
            "invalid-mode"
            | "invalid-identity"
            | "malformed-env"
            | "oversized-env"
            | "partial-retained"
            | "pending-intent"
            | "running-force-refused"
            | "same-phy-dedicated"
            | "retained-interface-drift"
            | "large-phy"
            | "native-phy-timeout"
            | "owner-generation-mismatch"
            | "owner-pending"
            | "degraded-owner" => Self::NoChange,
            "publish-rollback" => Self::Rollback,
            "foreign-publish" | "crash-publish" => Self::Interrupted,
            "foreign-NM-rule" | "symlink-NM-rule" => Self::UnownedRule,
            "intent-stat-failed" => Self::OrphanedStage,
            "setup-failed" | "hostapd-failed" | "dnsmasq-failed" | "cleanup-failed" => {
                Self::ServiceFailure
            }
            "fresh-dedicated" | "retained-dedicated" => Self::Ready(Mode::Dedicated),
            "fresh-concurrent"
            | "retained-concurrent"
            | "stale-auto"
            | "shared-two-slot"
            | "multiline-combinations" => Self::Ready(Mode::Concurrent),
            "retained-exclusive"
            | "legacy-exclusive"
            | "active-retained-owner"
            | "no-combinations"
            | "split-combinations"
            | "shared-one-slot"
            | "ap-vlan-only"
            | "private-secrets" => Self::Ready(Mode::Exclusive),
            _ => anyhow::bail!("Unknown AP bootstrap case {name}"),
        })
    }
}

fn check_effects(trial: &Experiment, expected: &Expected) -> AnyhowResult<()> {
    ensure!(
        !Path::new("/etc/unexpected-execution").try_exists()?
            && !trial.diagnostic.contains("test-only-password"),
        "AP assertion: executed or revealed retained input"
    );
    let mut started = false;
    for call in &trial.state.calls {
        if call.tool == "systemctl" {
            let operation = call
                .args
                .first()
                .context("Missing service action")?
                .as_str();
            started |= matches!(operation, "start" | "restart");
            ensure!(
                matches!(expected, Expected::ServiceFailure | Expected::Ready(_))
                    || !matches!(
                        operation,
                        "enable"
                            | "disable"
                            | "start"
                            | "restart"
                            | "stop"
                            | "daemon-reload"
                            | "mask"
                            | "reenable"
                    ),
                "AP assertion: unexpected service effect"
            );
        }
        ensure!(
            started || call.tool != "iw" || !call.args.iter().any(|a| a == "add"),
            "AP assertion: capability detection created an interface"
        );
    }
    Ok(())
}

pub(super) fn exercise(name: &str) -> AnyhowResult<Experiment> {
    let expected = Expected::for_case(name)?;
    let mut trial = Experiment::start(radio_state(name)?)?;
    let before = configure(name)?;
    let root = Path::new(CONFIG);
    let deferred = if matches!(expected, Expected::ServiceFailure) {
        "0"
    } else {
        "1"
    };
    trial
        .args
        .insert("DEFER_SERVICE_ACTIVATION", deferred.into());
    if matches!(
        name,
        "publish-rollback" | "foreign-publish" | "crash-publish" | "running-force-refused"
    ) {
        trial.args.insert("FORCE_REGENERATE", "1".into());
    }
    trial.invoke(
        BOOT_SCRIPT,
        matches!(expected, Expected::Ready(_) | Expected::Wired),
    )?;
    check_effects(&trial, &expected)?;
    let intent = root.join(INTENT);
    match expected {
        Expected::Ready(mode) => verify_ready(&trial, name, &before, mode)?,
        Expected::Wired => {
            for file in NAMES {
                ensure!(
                    !root.join(file).try_exists()?,
                    "AP assertion: configuration without AP hardware"
                );
            }
        }
        Expected::NoChange => intact(&before)?,
        Expected::Rollback => {
            intact(&before)?;
            ensure!(
                !intent.try_exists()?,
                "AP assertion: rollback left publication intent"
            );
        }
        Expected::Interrupted => {
            let evidence = stage()?.join("old-ap-env");
            let original = before.get("ap-env").context("No previous generation")?;
            let fenced = fs::read(&intent)?;
            original.check(&evidence)?;
            trial.invoke(BOOT_SCRIPT, false)?;
            check_effects(&trial, &expected)?;
            ensure!(
                !fenced.is_empty() && fs::read(&intent)? == fenced,
                "AP assertion: retry lost recovery fence"
            );
            original.check(&evidence)?;
            if name == "foreign-publish" {
                ensure!(
                    fs::read_to_string(root.join("ap-env"))? == "FOREIGN=preserve\n",
                    "AP assertion: unowned publication changed"
                );
            }
        }
        Expected::UnownedRule => {
            ensure!(
                fs::read_to_string(RULE)? == POLICY,
                "AP assertion: overwrote NM policy"
            );
            if name == "symlink-NM-rule" {
                ensure!(
                    fs::read_link(RULE)? == Path::new("/etc/foreign-policy")
                        && fs::read_to_string("/etc/foreign-policy")? == POLICY,
                    "AP assertion: symlink policy changed"
                );
            }
        }
        Expected::OrphanedStage => {
            let preserved = stage()?;
            ensure!(
                intent.is_file() && NAMES.iter().all(|file| preserved.join(file).is_file()),
                "AP assertion: lost staged publication"
            );
        }
        Expected::ServiceFailure => {
            let started = trial
                .state
                .calls
                .iter()
                .filter(|c| {
                    c.tool == "systemctl"
                        && matches!(
                            c.args.first().map(String::as_str),
                            Some("start" | "restart")
                        )
                })
                .filter_map(|c| c.args.last().map(String::as_str))
                .collect::<Vec<_>>();
            let prefix = match name {
                "setup-failed" => 1,
                "dnsmasq-failed" => 3,
                _ => 2,
            };
            ensure!(
                started == SERVICES[..prefix]
                    && Path::new(RECORD).try_exists()? == (name == "cleanup-failed"),
                "AP assertion: continued a refused activation or lost the recovery owner"
            );
        }
    }
    Ok(trial)
}
