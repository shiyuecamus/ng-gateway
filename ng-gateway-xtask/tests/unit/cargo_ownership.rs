//! Differential controls for production and test artifacts reported by Cargo.
use super::{build_prefix, events, libraries, programs, BenchProgram};
use crate::{
    verify::{abi::digest, native_build::select, peer::Peer},
    workspace_root,
};
use anyhow::{Context, Result as AnyhowResult};
use serde_json::{json, Value};
use std::{env, fs, path::Path};

/// Retained workers use the same Cargo owner contract as live builds, even if renamed.
#[test]
fn a_peer_basename_does_not_prove_the_owners_package_or_executable() -> AnyhowResult<()> {
    let work = tempfile::tempdir()?;
    let root = work.path().canonicalize()?;
    let package = root.join("ng-gateway-xtask/peers");
    let manifest = package.join("Cargo.toml");
    let source = package.join("src/main.rs");
    let target = root.join("target");
    let capture = target.join("lifecycle-performance");
    let name = "ng-gateway-verification-peer";
    let program = target.join("debug").join(name);
    let copy = capture.join(name);
    fs::create_dir_all(package.join("src"))?;
    fs::create_dir_all(target.join("debug"))?;
    fs::create_dir(&capture)?;
    fs::write(
        &manifest,
        format!("[package]\nname='{name}'\nversion='0.1.0'\n"),
    )?;
    fs::write(&source, "fn main() {}")?;
    fs::copy(env::current_exe()?, &program)?;
    fs::copy(&program, &copy)?;
    let sha = digest(&copy)?;
    let id = format!("path+file://{}#{name}@0.1.0", package.display());
    let declaration =
        json!({"name":name,"test":true,"src_path":source,"kind":["bin"],"crate_types":["bin"]});
    let meta = json!({"version":1,"workspace_root":root,"target_directory":target,"workspace_members":[id],
        "packages":[{"id":id,"name":name,"manifest_path":manifest,"source":null,"targets":[declaration],"features":{}}]});
    let metadata = capture.join("peer-metadata.stdout");
    fs::write(&metadata, serde_json::to_vec(&meta)?)?;
    let message = json!({"reason":"compiler-artifact","package_id":id,"target":declaration,"manifest_path":manifest,
        "features":[],"profile":{"test":false,"opt_level":"0","debug_assertions":true},
        "executable":program,"filenames":[program]});
    let events = capture.join("peer-build.stdout");
    let write = |value: &Value| {
        fs::write(
            &events,
            format!(
                "{value}\n{}\n",
                json!({"reason":"build-finished","success":true})
            ),
        )
    };
    write(&message)?;
    Peer::retained(&root, &capture, &sha)?;
    let mut changed = message.clone();
    changed["package_id"] = json!("other");
    write(&changed)?;
    assert!(
        Peer::retained(&root, &capture, &sha).is_err(),
        "Unrelated program selected by basename"
    );
    changed = message.clone();
    changed["target"]["src_path"] = json!(package.join("src/lib.rs"));
    write(&changed)?;
    assert!(Peer::retained(&root, &capture, &sha).is_err());
    write(&message)?;
    let mut other = meta;
    other["packages"][0]
        .as_object_mut()
        .context("Missing peer package")?
        .remove("source");
    fs::write(&metadata, serde_json::to_vec(&other)?)?;
    assert!(Peer::retained(&root, &capture, &sha).is_err());
    Ok(())
}

/// R012. A live library path doesn't attest to the bytes emitted earlier.
#[test]
fn native_case_image_is_bound_to_the_release_digest() -> AnyhowResult<()> {
    let root = workspace_root()?;
    let owner = tempfile::tempdir()?;
    let target = owner.path().canonicalize()?;
    fs::create_dir(target.join("release"))?;
    let image = target.join("release/libng_plugin_opcua_server.so");
    fs::write(&image, b"native image produced by Cargo")?;
    let package = "ng-gateway-northward/opcua-server";
    let record = json!({"reason":"compiler-artifact","profile":{"test":false},
        "target":{"crate_types":["cdylib"]},"manifest_path":root.join(package).join("Cargo.toml"),
        "filenames":[image]});
    let rows = [record];
    let images = json!({(image.to_str().context("Input path")?):digest(&image)?});
    assert_eq!(
        libraries(&root, &rows, &target, &images)?[package],
        json!(image)
    );
    fs::write(&image, b"changed after the Release build")?;
    let error = libraries(&root, &rows, &target, &images).unwrap_err();
    assert!(error
        .to_string()
        .contains("differs from the current Release build"));
    Ok(())
}

/// R013. Same basename in an older product directory is never a test input.
#[test]
fn integration_programs_cannot_escape_their_producing_build() -> AnyhowResult<()> {
    let root = workspace_root()?;
    let owner = tempfile::tempdir()?;
    let temp = owner.path().canonicalize()?;
    let manifest = root.join("ng-gateway-bin/Cargo.toml");
    let mut selected = Vec::new();
    for cohort in ["first", "second"] {
        let target = temp.join(cohort);
        let binary = target.join("release/ng-gateway-bin");
        fs::create_dir_all(target.join("release"))?;
        fs::write(&binary, cohort)?;
        let event = json!({"reason":"compiler-artifact","profile":{"test":false},
            "manifest_path":manifest,"executable":binary,"filenames":[binary],
            "target":{"name":"ng-gateway-bin","kind":["bin"]}});
        let rows = [event];
        let map = programs(&rows, &target)?;
        selected
            .push(map[manifest.to_str().context("Invalid manifest")?]["ng-gateway-bin"].clone());
        if cohort == "second" {
            assert!(programs(&rows, &temp.join("first"))
                .unwrap_err()
                .to_string()
                .contains("escaped its build"));
            let mut crossed = rows;
            crossed[0]["filenames"] = json!([selected[0]]);
            assert!(
                programs(&crossed, &target).is_err(),
                "Unbound program property"
            );
        }
    }
    assert_eq!(fs::read(&selected[1])?, b"second");
    Ok(())
}

fn native(root: &Path, name: &str, test: bool) -> Value {
    json!({"reason":"compiler-artifact","profile":{"test":test},
        "target":{"crate_types":["cdylib"]},"manifest_path":root.join(name).join("Cargo.toml")})
}

/// R014. Two real dependency units can have matching owner, feature set and SDK build ID.
#[test]
fn two_distinct_sdk_units_require_one_consistent_product_identity() -> AnyhowResult<()> {
    let root = workspace_root()?;
    let owner = tempfile::tempdir()?;
    let target = owner.path().canonicalize()?;
    let deps = target.join("release/deps");
    fs::create_dir_all(&deps)?;
    let sdk = root.join("ng-gateway-sdk");
    let id = format!("path+file://{}#0.5.0", sdk.display());
    let mut linked = Vec::new();
    for suffix in ["d450aa5ee6e1a375", "df5cd88d423a736b"] {
        let file = deps.join(format!("libng_gateway_sdk-{suffix}.rlib"));
        fs::write(&file, suffix)?;
        linked.push(json!({"reason":"compiler-artifact","package_id":id,"manifest_path":sdk.join("Cargo.toml"),
            "profile":{"test":false},"features":[],"filenames":[file],"target":{"name":"ng_gateway_sdk","crate_types":["lib"]}}));
    }
    let script = json!({"reason":"build-script-executed","package_id":id,"env":[["NG_SDK_BUILD_ID","d".repeat(64)]]});
    let plugin = "ng-gateway-northward/thingsboard";
    let mut products = json!([
        linked[0],
        script,
        native(&root, plugin, true),
        native(&root, "ng-gateway-southward/modbus", false),
        linked[1]
    ]);
    let verify = |rows: &Value| {
        select(
            &root,
            rows.as_array().context("No products")?,
            &target,
            None,
        )
    };
    let host = verify(&products)?;
    assert_eq!(host["features"], json!([]));
    let mut duplicate = products.clone();
    duplicate[4] = linked[0].clone();
    assert!(verify(&duplicate)
        .unwrap_err()
        .to_string()
        .contains("Duplicate or redirected SDK"));
    let mut changed = products.clone();
    changed[4]["features"] = json!(["different"]);
    assert!(verify(&changed)
        .unwrap_err()
        .to_string()
        .contains("Different production SDK"));
    let mut repeated = products.clone();
    repeated
        .as_array_mut()
        .context("No products")?
        .push(script.clone());
    assert!(verify(&repeated)
        .unwrap_err()
        .to_string()
        .contains("one SDK build script"));
    let mut missing = products.clone();
    missing.as_array_mut().context("No products")?.remove(1);
    assert!(verify(&missing).is_err());
    products[2] = native(&root, plugin, false);
    products.as_array_mut().context("No products")?.pop();
    assert_eq!(
        select(
            &root,
            products.as_array().context("No products")?,
            &target,
            Some(&host)
        )?,
        json!([2, 3])
    );
    products[1]["env"][0][1] = json!("e".repeat(64));
    let error = select(
        &root,
        products.as_array().context("No products")?,
        &target,
        Some(&host),
    )
    .unwrap_err();
    assert!(error
        .to_string()
        .contains("Native products used SDK features"));
    let unrelated = deps.join("libunrelated-0000000000000000.rlib");
    fs::write(&unrelated, b"another crate")?;
    products[0]["filenames"] = json!([unrelated]);
    assert!(verify(&products).is_err(), "Unrelated SDK library admitted");
    Ok(())
}

/// Separate an unsuccessful test execution from a successful compilation.
#[test]
fn the_unique_build_terminal_precedes_all_raw_test_output() -> AnyhowResult<()> {
    let dir = tempfile::tempdir()?;
    let log = dir.path().join("cargo-test.stdout");
    let prefix = dir.path().join("cargo-artifacts.stdout");
    let build =
        "{\"reason\":\"compiler-message\"}\n{\"reason\":\"build-finished\",\"success\":true}\n";
    fs::write(
        &log,
        format!("{build}\nrunning 1 test\n{{\"type\":\"test\",\"event\":\"started\",\"name\":\"real\"}}\ntest real ... FAILED\n"),
    )?;
    assert_eq!(build_prefix(&log, &prefix)?, (build.len() as u64, true));
    assert_eq!(fs::read_to_string(&prefix)?, build);
    assert_eq!(events(&prefix)?.len(), 2);
    for (idx, bad) in [
        "{\"reason\":\"compiler-artifact\"}\n".to_owned(),
        format!("{build}{build}"),
        format!("{build}{{\"reason\":\"build-script-executed\",\"package_id\":\"late\"}}\n"),
        build.trim_end().to_owned(),
        build.replace("true", "1"),
    ]
    .into_iter()
    .enumerate()
    {
        fs::write(&log, &bad)?;
        let path = dir.path().join(format!("bad-{idx}"));
        assert!(
            build_prefix(&log, &path).is_err(),
            "Unqualified Cargo terminal #{idx}"
        );
        assert!(!path.try_exists()?);
    }
    Ok(())
}

/// A generated spreadsheet and a mapping profiler have distinct Cargo owners even in a forged manifest.
#[test]
fn a_generator_cannot_take_the_mapping_profilers_coordinate() -> AnyhowResult<()> {
    let root = workspace_root()?;
    let temp = tempfile::tempdir()?;
    let target = temp.path().canonicalize()?;
    let release = target.join("release");
    fs::create_dir(&release)?;
    let tool = release.join("sdk_mapping_profile");
    fs::copy(env::current_exe()?, &tool)?;
    let events = target.join("events");
    let metadata = target.join("metadata");
    let name = "ng-gateway-bench";
    let package = root.join(name);
    let manifest = package.join("Cargo.toml");
    let id = format!("path+file://{}#0.0.0-boot", package.display());
    for (file, feature, pass) in [
        ("sdk_mapping_profile", "modbus", true),
        ("sdk_mapping_profile", "opcua", false),
        ("gateway_workload", "modbus", false),
    ] {
        let declaration = json!({"name":"sdk_mapping_profile","kind":["bin"],"crate_types":["bin"],"test":true,
            "src_path":package.join(format!("src/bin/{file}.rs"))});
        let message = json!({"reason":"compiler-artifact","target":declaration,"manifest_path":manifest,
            "package_id":id,"features":[feature],"profile":{"test":false,"debug_assertions":false,"opt_level":"s"},
            "executable":tool,"filenames":[tool]});
        fs::write(
            &metadata,
            serde_json::to_vec(
                &json!({"version":1,"workspace_root":root,"workspace_members":[id],
            "packages":[{"id":id,"manifest_path":manifest,"name":name,"features":{"modbus":[],"opcua":[]},"targets":[declaration]}]}),
            )?,
        )?;
        fs::write(
            &events,
            format!(
                "{message}\n{}\n",
                json!({"reason":"build-finished","success":true})
            ),
        )?;
        let result = BenchProgram::SdkMapping
            .select(&root, &metadata, &events, &target)
            .map(|tool| tool.executable);
        assert_eq!(result.is_ok(), pass, "{file} {feature}: {result:?}");
    }
    Ok(())
}
