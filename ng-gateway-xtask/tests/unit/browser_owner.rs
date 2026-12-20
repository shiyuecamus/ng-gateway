//! A failing Playwright command must execute inside one private directory and retire it.
use super::{catalog, Browser, Selection};
use crate::verify::{
    abi::digest,
    execution::{CommandSpec, RunContext},
};
use anyhow::{Context, Result as AnyhowResult};
use serde_json::json;
use std::{env, fs, path::Path, time::Duration};

/// R046. Equal labels with independent IDs are valid. Reuse or a retry never is.
#[test]
fn matching_playwright_totals_do_not_authorize_a_substitution() -> AnyhowResult<()> {
    let owner = tempfile::tempdir()?;
    let path = owner.path().canonicalize()?.join("report.json");
    let inventory = path.with_file_name("inventory.json");
    let case = json!({"ok":true,"id":"journey-one","file":"one.spec.ts","line":5,"column":1,"title":"first",
        "tests":[{"projectId":"","projectName":"","status":"expected","expectedStatus":"passed","results":[{"status":"passed","errors":[],"retry":0}]}]});
    let mut second = case.clone();
    second["id"] = json!("journey-two");
    let original = json!({"errors":[],"stats":{"expected":2,"skipped":0,"flaky":0,"unexpected":0},
        "suites":[{"specs":[case,second]}]});
    fs::write(&path, serde_json::to_vec(&original)?)?;
    let mut discovered = original.clone();
    discovered["stats"] = json!({"expected":0,"unexpected":0,"skipped":2,"flaky":0});
    for spec in discovered["suites"][0]["specs"]
        .as_array_mut()
        .context("Missing specs")?
    {
        spec["tests"][0]["status"] = json!("skipped");
        spec["tests"][0]["results"] = json!([]);
    }
    fs::write(&inventory, serde_json::to_vec(&discovered)?)?;
    assert_eq!(catalog::observe(&path, 2, &inventory)?["executed"], 2);
    let mut invalid = Vec::new();
    for (field, value) in [
        ("error", json!({"message":"a real assertion failed"})),
        ("error", json!(null)),
        (
            "errorLocation",
            json!({"file":"one.spec.ts","line":5,"column":1}),
        ),
    ] {
        let mut changed = original.clone();
        changed["suites"][0]["specs"][0]["tests"][0]["results"][0][field] = value;
        fs::write(&path, serde_json::to_vec(&changed)?)?;
        if catalog::observe(&path, 2, &inventory).is_ok() {
            invalid.push(field);
        }
    }
    let mut changed = original.clone();
    changed["suites"][0]["specs"]
        .as_array_mut()
        .context("No tests")?
        .push(json!({"id":"silent","ok":true,"tests":[]}));
    fs::write(&path, serde_json::to_vec(&changed)?)?;
    if catalog::observe(&path, 2, &inventory).is_ok() {
        invalid.push("empty spec");
    }
    fs::write(&path, serde_json::to_vec(&original)?)?;
    let mut changed = discovered.clone();
    changed["suites"][0]["specs"][0]["tests"][0]["status"] = json!("unexpected");
    fs::write(&inventory, serde_json::to_vec(&changed)?)?;
    if catalog::observe(&path, 2, &inventory).is_ok() {
        invalid.push("failed discovery");
    }
    assert!(
        invalid.is_empty(),
        "Accepted contradictory Playwright outcomes {invalid:?}"
    );
    fs::write(&inventory, serde_json::to_vec(&discovered)?)?;
    for key in ["file", "title", "id"] {
        let mut changed = original.clone();
        changed["suites"][0]["specs"][1][key] = json!("substitute");
        fs::write(&path, serde_json::to_vec(&changed)?)?;
        let e = catalog::observe(&path, 2, &inventory).expect_err("Substituted scoped discovery");
        assert!(
            e.to_string().contains("substituted journey")
                || e.to_string().contains("Missing Playwright journey"),
            "{e:#}"
        );
    }
    for (field, value) in [
        ("/id", json!("journey-one")),
        ("/tests/0/results/0/retry", json!(1)),
    ] {
        let mut changed = original.clone();
        *changed["suites"][0]["specs"][1]
            .pointer_mut(field)
            .context("Missing browser branch")? = value;
        fs::write(&path, serde_json::to_vec(&changed)?)?;
        let reason = catalog::observe(&path, 2, &inventory).expect_err("Invalid journey counted");
        assert!(
            reason
                .to_string()
                .contains("Repeated or retried Playwright journey"),
            "{reason:#}"
        );
    }
    Ok(())
}

/// R047. This compiled argument observer never opens a browser or reads a personal profile.
#[test]
fn browser_failure_preserves_status_and_retires_both_output_roots() -> AnyhowResult<()> {
    let controlled = tempfile::tempdir()?;
    let root = controlled.path().canonicalize()?;
    let run = RunContext::install()?;
    let binary = root.join("pnpm");
    let mut compiler = CommandSpec::tool("rustc", &root, Duration::from_secs(60))?;
    compiler.inherit(&["HOME", "RUSTUP_HOME", "RUSTUP_TOOLCHAIN"]);
    compiler
        .command()
        .args([
            "--edition=2021",
            "--crate-name",
            "playwright_contract",
            "-",
            "-o",
        ])
        .arg(&binary);
    let source=br#"
use std::{env,fs,io::Write,path::PathBuf};
fn main()->Result<(),Box<dyn std::error::Error>>{
    let args=env::args().skip(1).collect::<Vec<_>>();
    assert_eq!(&args[..5],["exec","playwright","test","--reporter=list,json","--output"]);
    let temp=env::var("TMPDIR")?;
    for key in ["HOME","TEMP","TMP"]{assert_eq!(env::var(key)?,temp);}
    let dir=PathBuf::from(&temp);
    assert_eq!(args[5],format!("{temp}/results"));
    assert_eq!(env::var("PLAYWRIGHT_JSON_OUTPUT_FILE")?,format!("{temp}/report.json"));
    for key in ["NG_PLAYWRIGHT_CHANNEL","PW_TEST_REUSE_CONTEXT","PW_TEST_CONNECT_WS_ENDPOINT","PWDEBUG","PLAYWRIGHT_CHROMIUM_EXECUTABLE_PATH"]{
        assert!(env::var_os(key).is_none(),"{key}");
    }
    assert!(matches!(args[6].as_str(),"--list"|"tests/e2e/opcua-read-window.spec.ts"));
    fs::create_dir(dir.join("results"))?;
    fs::write(dir.join("results/browser-data"),"isolated")?;
    writeln!(fs::OpenOptions::new().create(true).append(true).open(env::var("OBSERVED")?)?,"{temp}")?;
    std::process::exit(7)
}"#;
    compiler
        .run(&run, &root.join("observer"), source)?
        .require_success()?;
    let observed = root.join("observed");
    let instance = Browser {
        app: root.clone(),
        cache: root.clone(),
        pnpm: binary.clone(),
        launcher: binary.clone(),
        launcher_sha256: digest(&binary)?,
        cli: binary.clone(),
        cli_sha256: digest(&binary)?,
        shell: binary.clone(),
        shell_sha256: digest(&binary)?,
        identity: json!({}),
    };
    let before = env::var_os("NG_PLAYWRIGHT_CHANNEL");
    for selection in [Selection::Full, Selection::OpcuaWindow] {
        let error = instance
            .execute(&run, selection, |command| {
                command
                    .env("OBSERVED", &observed)
                    .env("NG_PLAYWRIGHT_CHANNEL", "chrome")
                    .env("PWDEBUG", "1")
                    .env("PW_TEST_CONNECT_WS_ENDPOINT", "ws://localhost:1")
                    .env("PW_TEST_REUSE_CONTEXT", "1")
                    .env("PLAYWRIGHT_CHROMIUM_EXECUTABLE_PATH", "foreign");
                Ok(())
            })
            .expect_err("Deliberate exit 7 must fail");
        assert!(error.to_string().contains("exit 7"), "{error:#}");
    }
    assert_eq!(env::var_os("NG_PLAYWRIGHT_CHANNEL"), before);
    let text = fs::read_to_string(observed)?;
    let [first, second]: [&str; 2] = text
        .lines()
        .collect::<Vec<_>>()
        .try_into()
        .map_err(|_| anyhow::anyhow!("Expected two observed paths"))?;
    assert_ne!(first, second);
    assert!(!Path::new(first).try_exists()? && !Path::new(second).try_exists()?);
    Ok(())
}

#[test]
fn discovery_and_execution_cannot_jointly_invent_a_monitor_journey() -> AnyhowResult<()> {
    let root = crate::workspace_root()?;
    let app = root.join(super::APP);
    let hash = "a".repeat(64);
    let mut shell = json!({"browser":super::SHELL,"revision":"1","version":"1.0.0.0","package":"1.58.0","manager":"pnpm@10.28.2",
        "config_sha256":digest(&app.join("playwright.config.ts"))?,"lock_sha256":digest(&root.join("ng-gateway-ui/pnpm-lock.yaml"))?});
    for key in [
        "executable_sha256",
        "registry_sha256",
        "launcher_sha256",
        "cli_sha256",
        "node_sha256",
        "pnpm_sha256",
    ] {
        shell[key] = json!(hash);
    }
    for selected in [
        Selection::Full,
        Selection::BrokerTime,
        Selection::Installation,
        Selection::OpcuaWindow,
        Selection::Monitor,
    ] {
        selected.declarations(&root, &shell)?;
    }
    let chosen = Selection::Monitor;
    let mut listing = json!(chosen.declarations(&root, &shell)?.journeys);
    let mut rows = listing.clone();
    let data = rows.as_object_mut().context("No Monitor journeys")?;
    let key = data.keys().next().context("Missing monitor")?.clone();
    for row in data.values_mut() {
        row["status"] = json!("passed");
        row["retry"] = json!(0);
    }
    let file = chosen.file().context("No monitor selection")?;
    let mut argv = json!([
        "/tools/pnpm",
        "exec",
        "playwright",
        "test",
        "--reporter=list,json",
        "--output",
        "/workspace/results",
        format!("tests/e2e/{file}")
    ]);
    let process = json!({"termination_signal":null,"external_signal":null,"exit_code":0,"term_sent":false,"kill_sent":false,
        "cleanup_error":null,"runner_error":null,"environment_stop":null,"unretired_group_members_after_leader_exit":[]});
    let mut report = json!({"command":argv,"stats":{"expected":3,"unexpected":0,"skipped":0,"flaky":0},"journeys":rows,
        "fixture_sha256":digest(&app.join("tests/e2e").join(file))?,"shell":shell,"state":"PASSED","process":process,"exit_code":0,
        "executed":3,"stdout_sha256":hash,"stderr_sha256":hash,"report_sha256":hash,"inventory_sha256":"b".repeat(64)});
    argv[6] = json!("/workspace/discovery/results");
    argv.as_array_mut()
        .context("No list arguments")?
        .push(json!("--list"));
    report["discovery"] = json!({"cases":listing,"process":process,"argv":argv,"stdout_sha256":hash,"stderr_sha256":hash,"report_sha256":"b".repeat(64)});
    chosen.review(&root, &report)?;
    for (field, value) in [
        ("title", json!("unregistered")),
        ("line", json!(900000)),
        ("column", json!(19)),
        ("project_id", json!("other")),
        ("project_name", json!("other")),
        ("file", json!("wrong.spec.ts")),
    ] {
        let mut altered = report.clone();
        altered["journeys"][&key][field] = value.clone();
        altered["discovery"]["cases"][&key][field] = value;
        altered["inventory_sha256"] = json!("c".repeat(64));
        altered["discovery"]["report_sha256"] = altered["inventory_sha256"].clone();
        assert!(chosen.review(&root, &altered).is_err(), "{field}");
    }
    let swapped = listing
        .as_object_mut()
        .context("No listing")?
        .remove(&key)
        .context("No ID")?;
    listing["invented"] = swapped;
    report["discovery"]["cases"] = listing;
    report["journeys"]["invented"] = report["journeys"]
        .as_object_mut()
        .context("No execution")?
        .remove(&key)
        .context("No case")?;
    assert!(chosen.review(&root, &report).is_err());
    Ok(())
}
