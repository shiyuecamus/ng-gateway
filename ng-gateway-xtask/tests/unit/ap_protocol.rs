//! Never accept a fixture that reuses the caller namespace, skips a command or changes its outcome.
use super::{digest, Namespaces, Suite};
use anyhow::Result as AnyhowResult;
use serde_json::json;
use std::{collections::BTreeSet, fs};

#[test]
fn experiment_roles_are_complete_and_positive_results_cannot_hide_a_refusal() -> AnyhowResult<()> {
    let bootstrap = Suite::Bootstrap.cases();
    let modes = Suite::Mode.cases();
    assert_eq!(bootstrap.len(), 41);
    assert_eq!(
        bootstrap.iter().filter(|c| c.expected[0].code == 0).count(),
        17
    );
    assert_eq!(modes.len(), 30);
    assert_eq!(modes.iter().map(|c| c.expected.len()).sum::<usize>(), 44);
    let outer = Namespaces {
        network: "net:[1]".into(),
        mount: "mnt:[2]".into(),
        process: "pid:[3]".into(),
    };
    for suite in [Suite::Bootstrap, Suite::Mode] {
        let mut names = BTreeSet::new();
        for case in suite.cases() {
            assert!(names.insert(case.name));
            let temp = tempfile::tempdir()?;
            let root = temp.path().canonicalize()?;
            let mut commands = Vec::new();
            for (i, step) in case.expected.iter().enumerate() {
                let stdout = root.join(format!("step-{i}.stdout"));
                let stderr = root.join(format!("step-{i}.stderr"));
                fs::write(&stdout, "private fixture")?;
                fs::write(&stderr, step.reason)?;
                commands.push(json!({"script":step.script,"exit_code":step.code,"calls":0,
                    "stdout_sha256":digest(&stdout)?,"stderr_sha256":digest(&stderr)?}));
            }
            let mut row = json!({"suite":suite,"name":case.name,
                "namespace":{"network":"net:[4]","mount":"mnt:[5]","process":"pid:[6]"},
                "pid":1,"interfaces":["lo"],"isolated_mounts":true,"real_user_radio_or_service_actions":false,
                "formal_acceptance":false,"commands":commands});
            case.check(suite, &outer, &row, &root)?;
            for (path, value) in [
                ("/pid", json!(42)),
                ("/namespace/network", json!(outer.network)),
                ("/namespace/process", json!(outer.process)),
                ("/namespace/mount", json!(outer.mount)),
                ("/interfaces", json!(["lo", "wlan0"])),
                ("/commands/0/stderr_sha256", json!("0".repeat(64))),
                ("/formal_acceptance", json!(true)),
                (
                    "/commands/0/exit_code",
                    json!(if case.expected[0].code == 0 { 1 } else { 0 }),
                ),
                ("/commands", json!([])),
            ] {
                let mut changed = row.clone();
                *changed.pointer_mut(path).expect("AP fixture field") = value;
                assert!(
                    case.check(suite, &outer, &changed, &root).is_err(),
                    "{path}"
                );
            }
            row["extra"] = json!("unsupported conclusion");
            assert!(case.check(suite, &outer, &row, &root).is_err());
        }
    }
    Ok(())
}
