//! Guest selection and registration are independent of the historical performance observer.
use super::{inspect, Manager, Scenario, Target, HOST, UNIT, XML};
use crate::{
    verify::cases::{self, Suite},
    workspace_root, Cli,
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use clap::Parser;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, env, fs, process::Command};
use uuid::Uuid;

/// R088. A machine cannot select another release, even for the last mandatory case.
#[test]
fn service_selection_keeps_all_cases_and_the_original_guest_identity() -> AnyhowResult<()> {
    assert!(Manager::select(Target::MacArm, None)
        .is_err_and(|e| e.to_string().contains("Linux user manager")));
    for name in ["", "-m", ".", "guest/other", "one two"] {
        assert!(Manager::select(Target::MacArm, Some(name)).is_err());
        assert!(Cli::try_parse_from([
            "xtask",
            "verify",
            "system",
            "--suite",
            "lifecycle",
            "--systemd-machine",
            name
        ])
        .is_err());
    }
    assert!(matches!(
        Manager::select(Target::LinuxArm, None)?,
        Manager::Local(Target::LinuxArm)
    ));
    assert!(Manager::select(Target::LinuxIntel, Some("guest")).is_err());
    assert!(matches!(
        Manager::select(Target::MacIntel, Some("fixture-1"))?,
        Manager::Guest("fixture-1")
    ));
    assert_eq!(
        Scenario::ALL.map(Scenario::name),
        [
            "lifecycle",
            "watchdog",
            "startup-deadline",
            "shutdown-deadline"
        ]
    );
    let root = workspace_root()?;
    let mut cases = BTreeMap::new();
    let selected = BTreeMap::from([
        (HOST.into(), "a".repeat(64)),
        (UNIT.into(), super::digest(&root.join(super::SERVICE_FILE))?),
        (XML.into(), "c".repeat(64)),
        ("runner".into(), "d".repeat(64)),
    ]);
    let mut visits = 0;
    for case in Scenario::ALL {
        visits += 1;
        let id = Uuid::new_v4().simple().to_string();
        let name = format!("ng-lifecycle-{id}.service");
        let recovery = format!("ng-lifecycle-recovery-{id}.service");
        let policy = json!({"Description":name,"Type":"notify","NotifyAccess":"main","KillMode":"mixed","WatchdogUSec":"30s",
            "TimeoutStartUSec":"1min 30s","TimeoutStopUSec":"1min 30s","ActiveState":"active","SubState":"running",
            "Restart":"on-failure","MainPID":"500","NRestarts":"0","WatchdogTimestampMonotonic":"10"});
        let prior = Uuid::new_v4().to_string();
        let active = Uuid::new_v4().to_string();
        let mut record = json!({"case":case,"manager":"systemd 255 (255)","uid":10,"service":name,"invocation":id,
            "retired":[name,recovery],"host_sha256":selected[HOST],
            "unit_sha256":selected[UNIT],"validator_sha256":selected[XML],"runner_sha256":selected["runner"],
            "properties":{"Type":"notify","NotifyAccess":"main","KillMode":"mixed","Restart":"on-failure","RestartSec":"2",
            "TimeoutStartSec":"90s","TimeoutStopSec":"90s","WatchdogSec":"30s"},
            "database_device":7,"database_inode":42,"original_rows":[[0,prior,null]],
            "process":{"memory":{"VmRSS":"1 kB","VmSize":"5 kB","VmHWM":"2 kB","VmStk":"1 kB"},"threads":{"main":1}}});
        if case != Scenario::StartupDeadline {
            record["rows"] = json!([[0, active, null], [1, prior, null]]);
            let exit = json!({"run_id":active,"outcome":"clean","deliveries":{"captured":0,"broker_acknowledged":0,"transport_flushed":0,
                "applied_locally":0,"not_applicable":0,"rejected":0,"unconfirmed":0}});
            if case == Scenario::ShutdownDeadline {
                record["retirement"] = exit;
            } else {
                record["exit_receipt"] = exit;
                record["prior_run"] = json!(prior);
            }
        }
        if matches!(case, Scenario::Lifecycle | Scenario::Watchdog) {
            record["first"] = policy.clone();
            record["subsequent_pulse"] = policy.clone();
            record["subsequent_pulse"]["WatchdogTimestampMonotonic"] = json!("11");
            record["restarted"] = policy.clone();
            record["restarted"]["NRestarts"] = json!("1");
            record["restarted"]["MainPID"] = json!("501");
            if case == Scenario::Watchdog {
                record["interruption"] = json!("SIGSTOP");
                record["watchdog_failure"] = policy;
                record["watchdog_failure"]["Result"] = json!("watchdog");
            } else {
                record["interruption"] = json!("SIGKILL");
                record["watchdog_failure"] = Value::Null;
            }
        } else {
            record["owner"] = policy.clone();
            record["deadline"] = policy.clone();
            record["deadline"]["ActiveState"] = json!("failed");
            record["deadline"]["Restart"] = json!("no");
            record["deadline"]["Result"] = json!("timeout");
            record["deadline"]["ExecMainStatus"] = json!("9");
            record["seconds"] = json!(90.1);
            if case == Scenario::StartupDeadline {
                record["owner"]["ActiveState"] = json!("activating");
                record["unforwarded_notifications"] = json!(["READY=1", "WATCHDOG=1"]);
            } else {
                record["replacement"] = policy;
                record["replacement"]["Description"] = json!(recovery);
                record["replacement"]["MainPID"] = json!("501");
                record["ignored_signals"] = json!("1000");
            }
        }
        inspect(case, &record, &selected, 10, "255")?;
        cases.insert(case.name(), service_process(case, &record)?);
        let reject = |modified: &Value| {
            assert!(
                inspect(case, modified, &selected, 10, "255").is_err(),
                "Accepted {} {modified}",
                case.name()
            );
        };
        if case != Scenario::StartupDeadline {
            let exit = if case == Scenario::ShutdownDeadline {
                "retirement"
            } else {
                "exit_receipt"
            };
            let mut missing = record.clone();
            missing[exit]
                .as_object_mut()
                .context("No receipt")?
                .remove("run_id");
            reject(&missing);
            missing["rows"][0] = json!([0]);
            reject(&missing);
            for fake in [
                json!(0),
                Value::Null,
                json!(""),
                json!("not-a-uuid"),
                json!(Uuid::nil()),
                json!(prior),
                json!(active.to_uppercase()),
            ] {
                let mut equal = record.clone();
                equal[exit]["run_id"] = fake.clone();
                equal["rows"][0][1] = fake;
                reject(&equal);
            }
            let mut failed = record.clone();
            failed[exit]["deliveries"]["unconfirmed"] = json!(1);
            reject(&failed);
            for damaged in [
                json!([[0, active, 0], [1, prior, null]]),
                json!([[0, active, null], [1, prior, 0]]),
                json!([[0, active, null, null], [1, prior, null]]),
                json!([[0, active, null], [1, Uuid::new_v4(), null]]),
            ] {
                let mut bad = record.clone();
                bad["rows"] = damaged;
                reject(&bad);
            }
        }
        if case == Scenario::Lifecycle {
            let mut missing = record.clone();
            missing
                .as_object_mut()
                .context("Missing record")?
                .remove("watchdog_failure");
            reject(&missing);
            let mut mistyped = record.clone();
            mistyped["restarted"]["NRestarts"] = json!(1);
            reject(&mistyped);
        }
        let mut unowned = record.clone();
        unowned["database_inode"] = json!("42");
        reject(&unowned);
        unowned = record.clone();
        unowned["original_rows"] = json!([[0, "", null]]);
        reject(&unowned);
        if case == Scenario::ShutdownDeadline {
            for status in [json!(9), json!("+9"), json!("09"), Value::Null] {
                let mut bad = record.clone();
                bad["deadline"]["ExecMainStatus"] = status;
                reject(&bad);
            }
            record["host_sha256"] = json!("0".repeat(64));
            assert!(
                inspect(case, &record, &selected, 10, "255").is_err_and(|e| e
                    .to_string()
                    .contains("Unbound systemd result for shutdown-deadline"))
            );
        }
        assert!(inspect(case, &record, &selected, 11, "255")
            .is_err_and(|e| e.to_string().contains("different platform")));
    }
    assert_eq!(visits, 4);
    let group = json!({"execution":"local","uid":10,"target":Target::LinuxArm.triple(),
        "manager":"255","host_sha256":selected[HOST],"unit_sha256":selected[UNIT],
        "validator_sha256":selected[XML],"files":selected,"cases":cases});
    let installation = super::Installation {
        owner: Manager::select(Target::LinuxArm, None)?,
        host: &selected[HOST],
        validator: &selected[XML],
        runner: &selected["runner"],
    };
    let verify = |record: &Value| super::verify(&root, record, installation);
    verify(&group)?;
    let guest = super::Installation {
        owner: Manager::select(Target::MacArm, Some("private-guest"))?,
        ..installation
    };
    let mut remote = group.clone();
    remote["execution"] = json!("linux-guest");
    for scenario in Scenario::ALL {
        remote["cases"][scenario.name()]["command"]["argv"] = json!([
            "/usr/local/bin/orbctl",
            "run",
            "-m",
            "private-guest",
            "/work/ng-gateway-verification-peer",
            "systemd"
        ]);
    }
    super::verify(&root, &remote, guest)?;
    remote["cases"]["watchdog"]["command"]["argv"][3] = json!("other-machine");
    assert!(super::verify(&root, &remote, guest).is_err());
    for scenario in Scenario::ALL {
        remote["cases"][scenario.name()]["command"]["argv"][3] = json!("other-machine");
    }
    ensure!(
        super::verify(&root, &remote, guest).is_err(),
        "All cases silently switched to a different guest"
    );
    for changed in [
        super::Installation {
            host: &selected[XML],
            ..installation
        },
        super::Installation {
            validator: &selected[HOST],
            ..installation
        },
        super::Installation {
            runner: &selected[HOST],
            ..installation
        },
    ] {
        assert!(super::verify(&root, &group, changed).is_err());
    }
    let mut accepted = Vec::new();
    for (key, replacement) in [
        ("/host_sha256", json!("8".repeat(64))),
        ("/unit_sha256", json!("9".repeat(64))),
        ("/validator_sha256", json!("7".repeat(64))),
        ("/target", json!(Target::LinuxIntel.triple())),
        ("/execution", json!("linux-guest")),
        ("/manager", json!("55")),
        ("/cases/watchdog/command/argv/1", json!("different")),
        (
            "/cases/shutdown-deadline/command/log/path",
            json!("/work/lifecycle.stdout"),
        ),
        (
            "/cases/startup-deadline/command/elapsed_seconds",
            json!(0.0),
        ),
    ] {
        let mut changed = group.clone();
        *changed
            .pointer_mut(key)
            .context("Missing original test field")? = replacement;
        if verify(&changed).is_ok() {
            accepted.push(key);
        }
    }
    ensure!(
        accepted.is_empty(),
        "Accepted changed systemd evidence: {accepted:?}"
    );
    Ok(())
}

/// R091. Resolve the actual suite and declarations in a workspace with no historical archives.
#[test]
fn system_registration_requires_no_frozen_observer() -> AnyhowResult<()> {
    const FLAG: &str = "NG_TEST_ISOLATED_CATALOGUE";
    let suites = [
        (Suite::Lifecycle, "lifecycle", 68),
        (Suite::Collection, "collection", 57),
        (Suite::Delivery, "delivery", 52),
    ];
    if env::var_os(FLAG).is_some() {
        let root = workspace_root()?;
        ensure!(
            !root.join("ng-gateway-xtask/verification").try_exists()?,
            "Unexpected observer inputs"
        );
        for (suite, label, count) in suites {
            Cli::try_parse_from(["xtask", "verify", "system", "--suite", label])?;
            assert_eq!(cases::checked(suite)?.len(), count);
        }
        return Ok(());
    }
    let dir = tempfile::tempdir()?;
    let source = workspace_root()?;
    fs::write(
        dir.path().join("Cargo.toml"),
        "[workspace]\nmembers=[]\nresolver=\"2\"\n",
    )?;
    for (suite, _, _) in suites {
        for case in cases::registered(suite) {
            let path = dir.path().join(case.source);
            fs::create_dir_all(path.parent().context("No source directory")?)?;
            fs::copy(source.join(case.source), path)?;
        }
    }
    let result = Command::new(env::current_exe()?)
        .current_dir(dir.path())
        .env(FLAG, "true")
        .args([
            "--exact",
            "verify::lifecycle::manager::tests::system_registration_requires_no_frozen_observer",
            "--nocapture",
        ])
        .output()?;
    ensure!(
        result.status.success()
            && String::from_utf8_lossy(&result.stdout).contains("1 passed; 0 failed"),
        "System registration required an observer: {}",
        String::from_utf8_lossy(&result.stderr)
    );
    dir.close()?;
    Ok(())
}

fn service_process(case: Scenario, record: &Value) -> AnyhowResult<Value> {
    let mut raw = serde_json::to_vec(record)?;
    raw.push(b'\n');
    let sha = hex::encode(Sha256::digest(&raw));
    let prefix = format!("/work/{}", case.name());
    Ok(
        json!({"manager":record["manager"], "observed":record, "sha256":sha, "command":{
            "state":"PASSED","exit_code":0, "external_signal":null,"environment_stop":null,
            "termination_signal":null,"runner_error":null,"cleanup_error":null,"term_sent":false,
            "kill_sent":false,"unretired_group_members_after_leader_exit":[],
            "cwd":"/work", "argv":["/work/ng-gateway-verification-peer", "systemd"],
            "at_utc":"2026-12-16T00:00:00Z","free_bytes_at_start":null,"minimum_free_bytes":null,
            "monotonic_ns":{"start":1,"end":93000000001_u64},"elapsed_seconds":93.0,
            "log":{"bytes":raw.len(),"path":format!("{prefix}.stdout"),"sha256":sha},
            "stderr":{"bytes":0,"path":format!("{prefix}.stderr"),"sha256":hex::encode(Sha256::digest([]))}
        }}),
    )
}
