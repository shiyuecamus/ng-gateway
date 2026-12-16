//! The analyzer's wire format is positional. Counts alone cannot establish ownership.
use super::{verify_exchange, Analyzer, AnalyzerProduct};
use anyhow::{Context, Result as AnyhowResult};
use serde_json::json;
use std::{env, ffi::OsStr, fs, slice};

/// The analyzer's Cargo check must use the caller's bounded compilation slots.
#[test]
fn workspace_probe_preserves_the_job_budget_and_offline_boundary() -> AnyhowResult<()> {
    let private = tempfile::tempdir()?;
    let root = private.path().canonicalize()?;
    let target = root.join("target");
    let analyzer = Analyzer {
        executable: env::current_exe()?.canonicalize()?,
        sha256: "a".repeat(64),
        events: root.join("cargo.stdout"),
        events_sha256: "b".repeat(64),
    };
    let mut probe = analyzer.workspace(&root, &target)?;
    let command = probe.command();
    let selected = |name: &str| {
        command
            .get_envs()
            .find_map(|(key, value)| (key == name).then_some(value))
            .flatten()
    };
    let jobs = if env::var_os("CARGO_BUILD_JOBS").as_deref() == Some(OsStr::new("1")) {
        "1"
    } else {
        "2"
    };
    assert_eq!(selected("CARGO_BUILD_JOBS"), Some(OsStr::new(jobs)));
    assert_eq!(selected("CARGO_NET_OFFLINE"), Some(OsStr::new("true")));
    assert_eq!(selected("CARGO_TARGET_DIR"), Some(target.as_os_str()));
    assert!(selected("RUSTC_WRAPPER").is_none());
    assert!(selected("RUSTC_WORKSPACE_WRAPPER").is_none());
    Ok(())
}

#[test]
fn source_query_order_and_binding_identity_are_obligations() -> AnyhowResult<()> {
    let request = json!({"files":[{"file":"consumer.rs","queries":[
        {"kind":"resolve_path","span":{"start":1,"end":7}},
        {"kind":"resolve_path","span":{"start":12,"end":18}},
        {"kind":"resolve_type","span":{"start":21,"end":25}}
    ]},{"file":"binding.rs","queries":[
        {"kind":"resolve_module_binding","name":"First","expect":"absent"},
        {"kind":"resolve_module_binding","name":"Second","expect":"absent"}
    ]}]});
    let answer = json!({"target":null,"features":[],"test_cfg":false,"no_default_features":false,"all_targets":false,"files":[{"file":"consumer.rs","results":[
        {"kind":"resolved_path","span":{"start":1,"end":7}},
        {"kind":"resolved_path","span":{"start":12,"end":18}},
        {"kind":"resolved_type","span":{"start":21,"end":25}}
    ]},{"file":"binding.rs","results":[
        {"kind":"module_binding_absent","name":"First"},
        {"kind":"module_binding_absent","name":"Second"}
    ]}]});
    verify_exchange(&request, &answer)?;
    let mut accepted = Vec::new();
    for case in [
        "target absent",
        "cross target",
        "test scope",
        "features",
        "extra key",
        "count",
        "same kind",
        "other kind",
        "wrong span",
        "wrong binding",
        "wrong file",
        "same name different role",
    ] {
        let mut changed = answer.clone();
        let rows = changed["files"][0]["results"]
            .as_array_mut()
            .context("Missing fixture")?;
        match case {
            "target absent" => {
                changed
                    .as_object_mut()
                    .context("Not report")?
                    .remove("target");
            }
            "cross target" => changed["target"] = json!("aarch64-unknown-linux-gnu"),
            "test scope" => changed["test_cfg"] = json!(true),
            "features" => changed["features"] = json!(["extra-module"]),
            "extra key" => changed["other"] = json!(true),
            "count" => {
                rows.pop();
            }
            "same kind" => rows.swap(0, 1),
            "other kind" => rows[0]["kind"] = json!("resolved_method"),
            "wrong span" => rows[1]["span"]["end"] = json!(19),
            "wrong binding" => changed["files"][1]["results"]
                .as_array_mut()
                .context("Missing fixture")?
                .swap(0, 1),
            "wrong file" => changed["files"]
                .as_array_mut()
                .context("Missing source")?
                .swap(0, 1),
            "same name different role" => {
                changed["files"][1]["results"][0]["kind"] = json!("module_bindings")
            }
            _ => anyhow::bail!("Unknown test"),
        }
        if verify_exchange(&request, &changed).is_ok() {
            accepted.push(case);
        }
    }
    assert!(
        accepted.is_empty(),
        "misattributed HIR answers: {accepted:?}"
    );
    Ok(())
}

/// A familiar filename alone cannot authenticate an optimized HIR tool.
#[test]
fn release_analysis_requires_the_selected_non_test_cargo_unit() -> AnyhowResult<()> {
    let tmp = tempfile::tempdir()?;
    let workspace = tmp.path().canonicalize()?;
    let output = workspace.join("target");
    let exe = output.join("release/ng-gateway-semantic");
    fs::create_dir_all(output.join("release"))?;
    fs::write(&exe, b"owned file for inventory checks")?;
    let unit = json!({"reason":"compiler-artifact","manifest_path":workspace.join("Cargo.toml"),
        "target":{"name":"ng-gateway-semantic","kind":["bin"],"crate_types":["bin"],"src_path":workspace.join("src/main.rs")},
        "profile":{"test":false,"debug_assertions":false,"opt_level":"3"},
        "executable":exe,"filenames":[exe]});
    let read = |events: &[_]| AnalyzerProduct::select(&workspace, &output, events);
    assert_eq!(read(slice::from_ref(&unit))?, exe);
    assert!(read(&[unit.clone(), unit.clone()]).is_err());
    for (path, replacement) in [
        ("/profile/opt_level", json!("0")),
        ("/profile/test", json!(true)),
        ("/profile/debug_assertions", json!(true)),
        ("/target/src_path", json!(workspace.join("other.rs"))),
        (
            "/executable",
            json!(output.join("debug/ng-gateway-semantic")),
        ),
        ("/filenames/0", json!(workspace.join("unrelated"))),
    ] {
        let mut invalid = unit.clone();
        *invalid.pointer_mut(path).context("Missing Cargo field")? = replacement;
        assert!(read(&[invalid]).is_err(), "{path}");
    }
    Ok(())
}
