//! Wire roots are derived from registered Rust cases, never an independent list of UI files.
use super::{
    abi::digest,
    cases::{self, Suite},
    evidence::{decode, read_json, records},
    terminal,
};
use crate::workspace_root;
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File},
    path::{Path, PathBuf},
};

pub(super) fn rules() -> AnyhowResult<Value> {
    let mut groups = BTreeMap::<_, Vec<_>>::new();
    let mut roots = BTreeMap::new();
    for case in cases::checked(Suite::Contracts)? {
        for group in case.groups {
            groups.entry(group).or_default().push(case.id.clone());
        }
        let Some(key) = case.id.strip_suffix("-directional-roots") else {
            continue;
        };
        let resource = match key {
            "app-sub-patch" => "app-sub-update",
            _ => key.strip_suffix("-page").unwrap_or(key),
        };
        let family = case
            .name
            .strip_prefix("management::")
            .and_then(|v| v.split_once("::"))
            .context("Missing management test owner")?
            .0;
        let module = match resource {
            "engineering-mapping"
            | "engineering-publication"
            | "engineering-publish"
            | "engineering-contract" => "engineering::publication",
            "engineering-compare" => "engineering::comparison",
            "engineering-browse" => "engineering::browse",
            _ => family,
        };
        ensure!(
            case.package == "ng-gateway-contracts"
                && case.target == "lib"
                && case.name.starts_with(&format!("management::{module}::")),
            "Wrong wire test owner {}",
            case.id
        );
        let operation = match resource {
            "control-history" => "page",
            "lifecycle" => "status",
            "network" => "configuration",
            "certificate" => "preview",
            "ws-monitor" | "ws-metrics" => "stream",
            "system-logs" => "list",
            "device-directory" => "browse",
            _ if key.ends_with("-page") => "page",
            _ => {
                resource
                    .rsplit_once('-')
                    .context("Unknown management wire operation")?
                    .1
            }
        };
        let variable = format!(
            "NG_GATEWAY_{}_{}_SCHEMA_OUTPUT",
            family.to_uppercase(),
            operation.to_uppercase()
        );
        let prefix = if operation == "page" {
            format!("{resource}-page")
        } else {
            resource.to_owned()
        };
        let directory = match resource {
            "network" | "ws-monitor" | "ws-metrics" => "packages/types/src/generated",
            "system-logs" | "system-log-cleanup" | "system-log-download" => {
                "packages/effects/layouts/src/widgets/preferences/blocks/logging/generated"
            }
            _ => "apps/web-antd/src/api/generated",
        };
        let mut types = vec![format!("{prefix}-request.d.ts")];
        let mut schemas = vec!["input.schema.json"];
        if resource != "system-log-download" {
            types.push(format!("{prefix}-view.d.ts"));
            schemas.extend(["output.schema.json", "response.json"]);
        }
        let coordinate = json!({"id":case.id,"name":case.name,"source":case.source,"module":module,
            "schema_output_variable":variable,"prefix":prefix,"declarations":types,"schemas":schemas,"directory":directory});
        ensure!(
            roots.insert(resource.to_string(), coordinate).is_none(),
            "Duplicate root {resource}"
        );
    }
    ensure!(
        roots.len() >= 56,
        "Missing directional management contracts"
    );
    Ok(json!({"roots":roots,"obligations":groups}))
}

pub(super) fn obligations(actual: &Value) -> AnyhowResult<Value> {
    let expected = &rules()?["obligations"];
    ensure!(actual == expected, "Invalid contract obligation assignment");
    Ok(Value::Null)
}

fn checked(path: &Path) -> AnyhowResult<String> {
    ensure!(
        path.is_file() && path.canonicalize()? == path && path.metadata()?.len() > 0,
        "Missing or redirected wire input {}",
        path.display()
    );
    digest(path)
}

fn stage(path: &Path, cwd: &Path, argv: &Value) -> AnyhowResult<()> {
    let evidence = path.with_extension("json");
    let record: Value = read_json(&evidence)?;
    ensure!(
        evidence.canonicalize()? == evidence
            && record["state"] == "PASSED"
            && record["exit_code"] == 0
            && record["cwd"] == json!(cwd)
            && record["argv"] == *argv,
        "Wrong directional contract invocation or status: {}",
        path.display()
    );
    for suffix in ["stdout", "stderr"] {
        let log = path.with_extension(suffix);
        let name = log
            .file_name()
            .and_then(|n| n.to_str())
            .context("Invalid generator log name")?;
        ensure!(
            log.canonicalize()? == log && record["logs_sha256"][name] == digest(&log)?,
            "Stale directional diagnostics at {}",
            log.display()
        );
    }
    Ok(())
}

fn generator(root: &Path, directory: &Path) -> AnyhowResult<(PathBuf, String)> {
    let locked =
        root.join("ng-gateway-xtask/tests/fixtures/policy/CT007/directional_schema/package.json");
    let package: Value = read_json(&locked)?;
    let pnpm = package["packageManager"]
        .as_str()
        .filter(|name| name.starts_with("pnpm@"))
        .context("No pinned schema tool")?;
    let install = directory.join("tool-install");
    let terminal: Value = read_json(&install.with_extension("json"))?;
    let tool = PathBuf::from(
        terminal["cwd"]
            .as_str()
            .context("Missing generator install path")?,
    );
    ensure!(
        tool.parent() == Some(directory)
            && tool
                .file_name()
                .and_then(|v| v.to_str())
                .is_some_and(|name| name.starts_with("tool-")),
        "Directional generator escaped the worker directory"
    );
    stage(
        &install,
        &tool,
        &json!([
            "corepack",
            pnpm,
            "install",
            "--frozen-lockfile",
            "--ignore-scripts"
        ]),
    )?;
    Ok((tool, pnpm.to_owned()))
}

pub(super) fn outputs(facts: &Value) -> AnyhowResult<Value> {
    let root = workspace_root()?;
    let directory = Path::new(
        facts["directory"]
            .as_str()
            .context("No generated contract directory")?,
    );
    let report = &facts["report"];
    let cases = report["cases"]
        .as_array()
        .context("No generated contracts")?;
    let contract = rules()?;
    let roots = contract["roots"]
        .as_object()
        .context("Missing wire roots")?;
    ensure!(
        report["profile"] == "release"
            && cases.len() == roots.len()
            && report["roots"] == json!(roots.keys().collect::<Vec<_>>()),
        "Missing or out-of-order directional roots"
    );
    let inputs = report["inputs_sha256"]
        .as_object()
        .context("Missing contract input digests")?;
    ensure!(!inputs.is_empty(), "Empty contract input");
    for (name, hash) in inputs {
        let path = root.join(name);
        ensure!(
            path.starts_with(&root) && hash == &digest(&path)? && path.canonicalize()? == path,
            "Direction input changed: {name}"
        );
    }
    let (tool, pnpm) = generator(&root, directory)?;
    let ui = root.join("ng-gateway-ui");
    let mut outputs = BTreeMap::new();
    let mut artifacts = BTreeSet::new();
    for ((resource, rule), case) in roots.iter().zip(cases) {
        ensure!(
            case["resource"] == *resource
                && ["id", "name", "schema_output_variable"]
                    .iter()
                    .all(|&key| rule[key] == case[key]),
            "Wrong directional case: {resource}"
        );
        let file = case["artifact"]
            .as_str()
            .context("Missing Rust generator executable")?;
        let sha = case["artifact_sha256"]
            .as_str()
            .context("Missing generator digest")?;
        if artifacts.insert((file, sha)) {
            ensure!(
                checked(Path::new(file))? == sha,
                "Replaced directional test artifact"
            );
        }
        let resource_dir = directory.join(resource);
        let source = case["name"].as_str().context("Missing source test")?;
        let variable = rule["schema_output_variable"]
            .as_str()
            .context("Missing schema variable")?;
        let prefix = rule["prefix"]
            .as_str()
            .context("Missing wire case prefix")?;
        let consumer = ui
            .join("apps/web-antd/tests/types")
            .join(format!("{prefix}.ts"));
        let declarations = ui.join(
            rule["directory"]
                .as_str()
                .context("No UI declaration directory")?,
        );
        let schema = resource_dir.join("schema");
        stage(
            &resource_dir.join("rust"),
            &root.join("ng-gateway-contracts"),
            &json!([
                "env",
                format!("{variable}={}", schema.display()),
                file,
                source,
                "--exact",
                "--test-threads=1"
            ]),
        )?;
        stage(
            &resource_dir.join("generator"),
            &ui,
            &json!([
                "node",
                tool.join("page_contract_codegen.mjs"),
                resource,
                schema,
                resource_dir.join("typescript"),
                declarations
            ]),
        )?;
        stage(
            &resource_dir.join("consumer"),
            &tool,
            &json!([
                "corepack",
                pnpm,
                "exec",
                "tsc",
                "--strict",
                "--noEmit",
                "--target",
                "es2022",
                "--module",
                "esnext",
                "--moduleResolution",
                "bundler",
                consumer
            ]),
        )?;
        let bound = facts["cases"]
            .as_array()
            .context("Missing bound contract cases")?;
        let mut actual = bound.iter().filter(|row| row["id"] == case["id"]);
        let selected = actual.next().context("Missing generating case")?;
        ensure!(
            actual.next().is_none()
                && selected["package"] == "ng-gateway-contracts"
                && selected["target"] == "lib"
                && selected["state"] == "PASSED"
                && selected["name"] == source
                && selected["artifact"] == file
                && selected["artifact_sha256"] == sha,
            "Unbound directional generation: {resource}"
        );

        for stage in ["rust", "generator", "consumer"] {
            let log = terminal::log(&resource_dir.join(format!("{stage}.stdout")))?;
            if stage == "rust" {
                ensure!(
                    cases::passed(
                        &log,
                        rule["name"].as_str().context("Missing declaration case")?
                    ),
                    "Rust did not execute {resource}"
                );
            } else {
                let stderr = terminal::log(&resource_dir.join(format!("{stage}.stderr")))?;
                for line in log.lines().chain(stderr.lines()) {
                    ensure!(
                        !line.contains("error TS") && !line.trim_start().starts_with("Error:"),
                        "Unresolved TypeScript diagnostic for {resource}"
                    );
                }
            }
        }
        for (kind, names) in [("schema", "schemas"), ("typescript", "declarations")] {
            let names = rule[names]
                .as_array()
                .context("Missing contract directions")?;
            let location = resource_dir.join(kind);
            ensure!(
                fs::read_dir(&location)?.count() == names.len(),
                "Additional or missing outputs for {resource}/{kind}"
            );
            for name in names {
                let file = name.as_str().context("Invalid output name")?;
                let hash = checked(&location.join(file))?;
                if kind == "typescript" {
                    let published = root
                        .join("ng-gateway-ui")
                        .join(
                            rule["directory"]
                                .as_str()
                                .context("Missing declaration owner")?,
                        )
                        .join(file);
                    ensure!(
                        checked(&published)? == hash
                            && inputs
                                .get(
                                    published
                                        .strip_prefix(&root)?
                                        .to_str()
                                        .context("Invalid declaration path")?
                                )
                                .is_some_and(|v| v == &hash),
                        "Directional declaration differs from its UI consumer: {file}"
                    );
                }
                outputs.insert(format!("{resource}/{kind}/{file}"), hash);
            }
        }
    }
    ensure!(artifacts.len() == 1, "Mixed contract test artifacts");
    Ok(serde_json::to_value(outputs)?)
}

pub(super) fn compiler(facts: &Value) -> AnyhowResult<Value> {
    let source = Path::new(
        facts["source"]
            .as_str()
            .context("Missing compiler source")?,
    );
    let raw = Path::new(
        facts["diagnostics"]
            .as_str()
            .context("Missing compiler output")?,
    );
    let status = &facts["status"];
    let bytes = fs::read(source)?;
    let mut errors = Vec::new();
    records(raw, |_, line| {
        let diagnostic: Value = decode(line.as_bytes())?;
        if diagnostic["level"] == "error"
            && !diagnostic["message"]
                .as_str()
                .is_some_and(|s| s.starts_with("aborting due to "))
        {
            errors.push(diagnostic);
        }
        Ok(())
    })?;
    let mut result = json!({"source_sha256":checked(source)?,"exit_code":status});
    if facts["kind"] == "sort" {
        let name = source
            .file_name()
            .and_then(|s| s.to_str())
            .context("Missing fixture name")?;
        ensure!(
            matches!(name, "pure.rs" | "legacy.rs" | "orphan.rs"),
            "Unexpected sorting case {name}"
        );
        let fixture =
            workspace_root()?.join("ng-gateway-xtask/tests/fixtures/policy/AR002/sort_ownership");
        let descriptor: Value = decode(File::open(fixture.join("expected.json"))?)?;
        let expected = descriptor.get(name).context("Missing sort obligation")?;
        ensure!(
            checked(&fixture.join(name))? == result["source_sha256"],
            "Changed sort consumer"
        );
        if expected.is_null() {
            ensure!(
                status == 0 && errors.is_empty(),
                "Pure sorting API did not compile"
            );
        } else {
            ensure!(
                status == 1 && errors.len() == 1,
                "Unexpected sorting rejection"
            );
            let error = &errors[0];
            let message = expected["message"]
                .as_str()
                .context("Missing expected message")?;
            let fragment = expected["source"]
                .as_str()
                .context("Missing expected code")?;
            ensure!(
                error["code"]["code"] == expected["code"]
                    && error["message"]
                        .as_str()
                        .is_some_and(|s| s.contains(message))
                    && error["spans"]
                        .as_array()
                        .is_some_and(|spans| spans.iter().any(|s| s["is_primary"] == true
                            && s["file_name"] == facts["source"]
                            && s["line_start"] == expected["line"]
                            && s["text"].as_array().is_some_and(|lines| lines.iter().any(
                                |line| line["text"]
                                    .as_str()
                                    .is_some_and(|text| text.contains(fragment))
                            )))),
                "Wrong primary sorting diagnostic"
            );
        }
        result["file"] = json!(name);
        result["libraries"] = facts["libraries"].clone();
        result["diagnostics"] = json!(errors
            .iter()
            .map(|err| &err["code"]["code"])
            .collect::<Vec<_>>());
        result["stderr_sha256"] = json!(digest(raw)?);
    } else {
        ensure!(facts["kind"] == "opcua", "Unknown compiler proof");
        let root = workspace_root()?;
        let key = source
            .strip_prefix(root.join("ng-gateway-southward/opcua/tests/macro_contract_compile"))?;
        result["source"] = json!(source.strip_prefix(&root)?);
        result["diagnostics"] = json!(errors.iter().map(|e| &e["message"]).collect::<Vec<_>>());
        match key.to_str() {
            Some("ignored_metadata_and_thirty_two.rs") => {
                ensure!(
                    status == 0 && errors.is_empty(),
                    "32 optional wire fields did not compile"
                );
                result["metadata_sha256"] = json!(checked(&raw.with_extension("rmeta"))?);
            }
            Some("thirty_three_optional.rs") => {
                ensure!(
                    status == 1 && !errors.is_empty(),
                    "33rd optional field did not fail compilation"
                );
                for error in errors {
                    ensure!(
                        error["message"]
                            == "OPC UA Binary structures support at most 32 optional fields"
                            && error["code"].is_null()
                            && error["spans"]
                                .as_array()
                                .is_some_and(|spans| spans.iter().any(|s| {
                                    let (Some(start), Some(end)) =
                                        (s["byte_start"].as_u64(), s["byte_end"].as_u64())
                                    else {
                                        return false;
                                    };
                                    s["is_primary"] == true
                                        && s["file_name"] == facts["source"]
                                        && bytes.get(start as usize..end as usize)
                                            == Some(&b"field_32"[..])
                                })),
                        "Unexpected optional-field diagnostic"
                    );
                }
            }
            _ => anyhow::bail!("Unexpected OPC UA compiler input"),
        }
    }
    Ok(result)
}
