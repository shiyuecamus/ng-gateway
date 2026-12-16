//! Mode transitions use the production setup, teardown and automatic provisioning scripts.
use super::{
    Experiment, Interface, Mode, State, Suite, AUTO_SCRIPT, DEDICATED, DNS, HOST, OWNER, RECORD,
    SETUP_SCRIPT, STATION, TEARDOWN_SCRIPT, VIRTUAL,
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use std::{
    fs::{self, File, Permissions},
    os::unix::fs::PermissionsExt,
    path::Path,
};

fn owner() -> bool {
    Path::new(RECORD).is_file()
}

fn environment(mode: Mode, mut state: State) -> AnyhowResult<Experiment> {
    state.radios.clear();
    let mut experiment = Experiment::start(state)?;
    experiment.args.extend([
        ("AP_MODE", mode.name().into()),
        ("AP_EXCLUSIVE", (mode == Mode::Exclusive).to_string()),
        ("STA_IFACE", STATION.into()),
        ("AP_IFACE", mode.interface().into()),
        ("UPLINK_IFACE", "eth9".into()),
        ("AP_IP", "10.47.0.1".into()),
        ("AP_PREFIX", "24".into()),
        ("NM_AUTOCONNECT_TIMEOUT_SEC", "1".into()),
        ("NM_AUTOCONNECT_POLL_SEC", "1".into()),
    ]);
    Ok(experiment)
}

impl Experiment {
    fn change(&mut self, name: &str) -> AnyhowResult<&mut Interface> {
        self.state
            .interfaces
            .get_mut(name)
            .context("Missing test interface")
    }
    fn run_mode(&mut self, script: &str, ok: bool) -> AnyhowResult<()> {
        self.invoke(script, ok)?;
        ensure!(
            !self.state.calls.iter().any(|c| c.tool == "iw"
                && c.args.iter().any(|a| a == "del")
                && c.target.as_deref() != Some(VIRTUAL)),
            "AP assertion: physical delete"
        );
        Ok(())
    }
    fn refuse_without_mutation(&mut self, script: &str) -> AnyhowResult<()> {
        let original = self.state.interfaces.clone();
        self.run_mode(script, false)?;
        ensure!(
            self.state.interfaces == original && !owner(),
            "AP assertion: unowned interface changed"
        );
        Ok(())
    }
}

pub(super) fn exercise(name: &str) -> AnyhowResult<Experiment> {
    let mode = match name {
        "dedicated"
        | "same-phy-dedicated"
        | "restore-refused"
        | "nm-handoff-refused"
        | "auto-skips-dedicated_card"
        | "unowned-physical-dedicated_card"
        | "invalid-dedicated-flag" => Mode::Dedicated,
        "exclusive"
        | "legacy-exclusive"
        | "auto-hostapd-refused"
        | "auto-dnsmasq-refused"
        | "invalid-exclusive-iface"
        | "unowned-physical-exclusive" => Mode::Exclusive,
        _ => Mode::Concurrent,
    };
    let mut initial = State::new(Suite::Mode)?;
    if name == "same-phy-dedicated" {
        initial
            .interfaces
            .get_mut(DEDICATED)
            .context("No dedicated interface")?
            .phy = 0;
    }
    let mut trial = environment(mode, initial)?;
    match name {
        "dedicated" => {
            trial.run_mode(SETUP_SCRIPT, true)?;
            ensure!(
                fs::metadata(OWNER)?.permissions().mode() & 0o777 == 0o700
                    && fs::metadata(RECORD)?.permissions().mode() & 0o777 == 0o600,
                "AP assertion: owner permissions"
            );
            let interface = trial.change(DEDICATED)?;
            ensure!(
                interface.address.as_deref() == Some("10.47.0.1/24")
                    && interface.mac == "00:11:22:33:44:90",
                "AP assertion: wrong dedicated address"
            );
            trial.args.extend([
                ("AP_MODE", "exclusive".into()),
                ("AP_EXCLUSIVE", "true".into()),
                ("AP_IFACE", STATION.into()),
            ]);
            trial.run_mode(TEARDOWN_SCRIPT, true)?;
            let interface = trial.change(DEDICATED)?;
            ensure!(
                interface.role == "managed"
                    && interface.managed
                    && !owner()
                    && !trial
                        .state
                        .calls
                        .iter()
                        .any(|c| c.tool == "iw" && c.args.iter().any(|a| a == "add" || a == "del")),
                "AP assertion: dedicated restoration"
            );
        }
        "unowned-physical-dedicated_card" | "unowned-physical-exclusive" => {
            trial.change(mode.interface())?.role = "AP".into();
            trial.refuse_without_mutation(SETUP_SCRIPT)?;
            ensure!(
                !trial
                    .state
                    .calls
                    .iter()
                    .any(|c| matches!(c.tool.as_str(), "ip" | "nmcli")
                        || c.tool == "iw" && c.args.iter().any(|a| a == "set")),
                "AP assertion: unowned physical operation"
            );
        }
        "concurrent" => {
            trial.run_mode(SETUP_SCRIPT, true)?;
            ensure!(
                trial.change(VIRTUAL)?.mac == "02:11:22:33:44:51",
                "AP assertion: derived address"
            );
            trial.run_mode(TEARDOWN_SCRIPT, true)?;
            ensure!(
                !trial.state.interfaces.contains_key(VIRTUAL)
                    && trial
                        .state
                        .calls
                        .iter()
                        .any(|c| c.args == ["wdev", "0x300", "del"])
                    && !owner(),
                "AP assertion: missing owned delete"
            );
        }
        "up-refused" => {
            trial.state.fault.link_up = true;
            trial.run_mode(SETUP_SCRIPT, false)?;
            ensure!(
                !owner() && !trial.state.interfaces.contains_key(VIRTUAL),
                "AP assertion: failed activation residue"
            );
        }
        "preexisting" => {
            let mut radio = trial.change(DEDICATED)?.clone();
            radio.role = "AP".into();
            trial.state.interfaces.insert(VIRTUAL.into(), radio);
            trial.refuse_without_mutation(SETUP_SCRIPT)?;
        }
        "exclusive" => {
            trial.run_mode(SETUP_SCRIPT, true)?;
            ensure!(
                trial.change(STATION)?.role == "AP",
                "AP assertion: not activated"
            );
            trial.args.insert("DEFER_NM_HANDOFF", "true".into());
            trial.run_mode(TEARDOWN_SCRIPT, true)?;
            let radio = trial.change(STATION)?;
            ensure!(
                radio.role == "managed" && !radio.managed && !owner(),
                "AP assertion: unexpected automatic NM handoff"
            );
        }
        "invalid-empty"
        | "invalid-false"
        | "invalid-unavailable"
        | "invalid-unknown"
        | "invalid-dedicated-flag"
        | "invalid-exclusive-iface"
        | "invalid-concurrent-iface"
        | "invalid-concurrent-flag" => {
            let (key, value) = match name {
                "invalid-empty" => ("AP_MODE", ""),
                "invalid-false" => ("AP_MODE", "false"),
                "invalid-unavailable" => ("AP_MODE", "unavailable"),
                "invalid-unknown" => ("AP_MODE", "unknown"),
                "invalid-dedicated-flag" => ("AP_EXCLUSIVE", "true"),
                "invalid-exclusive-iface" => ("AP_IFACE", DEDICATED),
                "invalid-concurrent-iface" => ("AP_IFACE", STATION),
                _ => ("AP_EXCLUSIVE", "garbage"),
            };
            trial.args.insert(key, value.into());
            trial.refuse_without_mutation(SETUP_SCRIPT)?;
            ensure!(
                trial.state.calls.is_empty(),
                "AP assertion: invalid mode reached a command"
            );
        }
        "same-phy-dedicated" => trial.refuse_without_mutation(SETUP_SCRIPT)?,
        "unknown-create" => {
            trial.state.fault.create_unknown = true;
            trial.run_mode(SETUP_SCRIPT, false)?;
            ensure!(
                owner() && trial.state.interfaces.contains_key(VIRTUAL),
                "AP assertion: unknown creation lost its owner"
            );
            let calls = trial.state.calls.len();
            trial.run_mode(SETUP_SCRIPT, false)?;
            trial.run_mode(TEARDOWN_SCRIPT, false)?;
            ensure!(
                owner() && !trial.state.calls[calls..].iter().any(|c| c.tool == "iw"),
                "AP assertion: mutated pending owner"
            );
        }
        "delete-refused" | "restore-refused" | "nm-handoff-refused" => {
            trial.run_mode(SETUP_SCRIPT, true)?;
            let original = fs::read(RECORD)?;
            trial.state.fault.delete = name == "delete-refused";
            trial.state.fault.restore = name == "restore-refused";
            trial.state.fault.handoff = name == "nm-handoff-refused";
            trial.run_mode(TEARDOWN_SCRIPT, false)?;
            ensure!(
                fs::read(RECORD)? == original,
                "AP assertion: failed retirement lost original owner"
            );
            trial.state.fault = Default::default();
            trial.run_mode(TEARDOWN_SCRIPT, true)?;
            ensure!(!owner(), "AP assertion: retry did not retire owner");
        }
        "name-reused" => {
            trial.run_mode(SETUP_SCRIPT, true)?;
            let mut replacement = trial.change(DEDICATED)?.clone();
            replacement.role = "AP".into();
            *trial.change(VIRTUAL)? = replacement;
            let copy = trial.state.interfaces.clone();
            trial.run_mode(TEARDOWN_SCRIPT, false)?;
            ensure!(
                owner() && trial.state.interfaces == copy,
                "AP assertion: replacement interface was claimed"
            );
        }
        "native-identity-unavailable" => {
            trial.state.fault.identity = true;
            trial.run_mode(SETUP_SCRIPT, false)?;
            ensure!(
                owner()
                    && trial.state.interfaces.contains_key(VIRTUAL)
                    && !trial
                        .state
                        .calls
                        .iter()
                        .any(|c| c.tool == "iw" && c.args.iter().any(|a| a == "del")),
                "AP assertion: deletion without a native identity"
            );
        }
        "owner-operation-lock" => {
            fs::create_dir(OWNER)?;
            fs::set_permissions(OWNER, Permissions::from_mode(0o700))?;
            let lock = File::create_new(Path::new(OWNER).join("lock"))?;
            lock.try_lock()?;
            trial.refuse_without_mutation(SETUP_SCRIPT)?;
            ensure!(
                !trial
                    .state
                    .calls
                    .iter()
                    .any(|c| matches!(c.tool.as_str(), "iw" | "ip" | "nmcli")),
                "AP assertion: radio accessed during competing operation"
            );
            lock.unlock()?;
        }
        "unowned-legacy-AP" => {
            let mut radio = Interface::virtual_ap(trial.change(STATION)?);
            radio.mac = "02:11:22:33:44:51".into();
            trial.state.interfaces.insert(VIRTUAL.into(), radio);
            trial.refuse_without_mutation(TEARDOWN_SCRIPT)?;
        }
        "legacy-exclusive" | "legacy-concurrent" => {
            trial.args.remove("AP_MODE");
            trial.run_mode(SETUP_SCRIPT, true)?;
            trial.run_mode(TEARDOWN_SCRIPT, true)?;
            ensure!(!owner(), "AP assertion: legacy mode did not release owner");
        }
        "auto-hostapd-refused" | "auto-dnsmasq-refused" => {
            let failed = if name == "auto-hostapd-refused" {
                HOST
            } else {
                DNS
            };
            trial.state.fault.fail_unit = Some(failed.into());
            trial.run_mode(AUTO_SCRIPT, false)?;
            ensure!(
                trial.change(STATION)?.role == "managed" && !owner(),
                "AP assertion: auto activation left the station in AP mode"
            );
        }
        "auto-skips-concurrent" | "auto-skips-dedicated_card" => {
            trial.run_mode(AUTO_SCRIPT, true)?;
            ensure!(
                trial.state.calls.is_empty(),
                "AP assertion: inapplicable auto provisioning ran"
            );
        }
        _ => anyhow::bail!("Unknown AP mode scenario {name}"),
    }
    if mode != Mode::Exclusive {
        trial.station_untouched()?;
    }
    Ok(trial)
}
