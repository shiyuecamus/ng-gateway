//! Refusal applies to failed probes as well as successful interpreter executions.
use super::{super::experiment::Environment, interpreter, invocation, Scope};
use anyhow::{Context, Result as AnyhowResult};
use std::path::Path;

#[test]
fn unsuccessful_hidden_probes_and_incomplete_execve_records_are_visible() -> AnyhowResult<()> {
    for line in [
        r#"execve("/usr/bin/python3", ["python3", "-V"], 0x0) = -1 ENOENT (No such file or directory)"#,
        r#"execveat(AT_FDCWD, "/private/bin/python", ["python", "-m", "pip"], 0x0, 0) = 0"#,
        r#"execve("/env/bin/pypy3", ["alias"], 0x0) = 0"#,
    ] {
        let (entry, success) = invocation(line)?.context("Missing attempt")?;
        assert!(interpreter(Path::new(entry)));
        assert_eq!(success, line.ends_with(" = 0"));
    }
    for line in [
        r#"execve("/opt/program beta", ["x"], 0x0) = 0"#,
        r#"execve("/usr/bin/py"..., ["x"], 0x0) = 0"#,
        r#"execve("/usr/bin/tool", ["x", ...], 0x0) = 0"#,
        r#"execveat(3, "", ["x"], 0x0, AT_EMPTY_PATH) = 0"#,
        r#"execve("/usr/bin/tool", ["x"], 0x0) <unfinished ...>"#,
    ] {
        assert!(invocation(line).is_err(), "{line}");
    }
    Ok(())
}

/// Source names and counts come from different fields of the compact trace.
#[test]
fn executable_names_must_agree_with_attempts_and_the_selected_probe() -> AnyhowResult<()> {
    let sha = "1".repeat(64);
    let raw = serde_json::json!({"traces":2,"processes":2,"attempts":2,"completed":2,
        "interpreter_attempts":0,"interpreter_execs":0,"inspected":2,
        "programs":{"cargo":1,"rustc":1},"original_sha256":sha,"images_sha256":sha,"links_sha256":sha});
    let parse = |v: &serde_json::Value| -> AnyhowResult<super::History> {
        Ok(serde_json::from_value(v.clone())?)
    };
    let check = |v: &serde_json::Value| parse(v)?.verify(Scope::Core);
    check(&raw)?;
    let mut passed = Vec::new();
    for (field, change) in [
        ("programs", serde_json::json!({"cargo":1,"python3":1})),
        ("programs", serde_json::json!({"cargo":1,"pip3":1})),
        ("programs", serde_json::json!({"cargo":1,"":1})),
        ("programs", serde_json::json!({"cargo":1,"/bin/rustc":1})),
        ("inspected", serde_json::json!(3)),
    ] {
        let mut altered = raw.clone();
        altered[field] = change;
        if check(&altered).is_ok() {
            passed.push(altered[field].clone());
        }
    }
    let mut control = raw.clone();
    control["traces"] = serde_json::json!(1);
    control["processes"] = serde_json::json!(1);
    control["interpreter_attempts"] = serde_json::json!(1);
    control["interpreter_execs"] = serde_json::json!(1);
    control["inspected"] = serde_json::json!(0);
    control["programs"] = serde_json::json!({"env":1,"python3":1});
    let confirm = |v: &serde_json::Value| parse(v)?.verify(Scope::Probe(Environment::Control));
    confirm(&control)?;
    for programs in [
        serde_json::json!({"env":1,"node":1}),
        serde_json::json!({"env":1,"pypy3":1}),
    ] {
        control["programs"] = programs;
        if confirm(&control).is_ok() {
            passed.push(control["programs"].clone());
        }
    }
    assert!(
        passed.is_empty(),
        "Accepted inconsistent trace evidence {passed:?}"
    );
    Ok(())
}

#[test]
fn a_process_tree_cannot_contain_an_orphan_without_an_exec_record() -> AnyhowResult<()> {
    let run = crate::verify::execution::RunContext::install()?;
    let scratch = tempfile::tempdir()?;
    let dir = scratch.path().canonicalize()?;
    std::fs::write(dir.join("exec.40"),concat!(
       "execve(\"/usr/bin/env\", [\"env\", \"python3\", \"--version\"], []) = 0\n",
       "execve(\"/usr/bin/python3\", [\"python3\", \"--version\"], []) = -1 ENOENT (No such file or directory)\n",
       "+++ exited with 127 +++\n"
    ))?;
    let trace = super::read(&dir, Scope::Probe(Environment::Plain), &run)?;
    assert_eq!(trace.interpreter_attempts, 1);
    std::fs::write(dir.join("exec.41"), "+++ exited with 0 +++\n")?;
    assert!(super::read(&dir, Scope::Probe(Environment::Plain), &run).is_err());
    Ok(())
}
