//! The generated identity is selected by the actual compiler dependency rule.
use super::generated;
use anyhow::Result as AnyhowResult;
use serde_json::json;
use std::fs;

#[test]
fn sdk_dep_info_rejects_second_build_script_shadow_root_and_repeated_library() -> AnyhowResult<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    let build = root.join("target");
    let deps = build.join("release/deps");
    let out = build.join("release/build/sdk-b/out");
    let other = build.join("release/build/sdk-a/out");
    let sdk = root.join("ng-gateway-sdk");
    for dir in [&deps, &out, &other, &sdk.join("src")] {
        fs::create_dir_all(dir)?;
    }
    let source = sdk.join("src/lib.rs");
    fs::write(&source, "")?;
    fs::write(root.join("shadow.rs"), "")?;
    let lib = deps.join("libng_gateway_sdk-1234567812345678.rlib");
    let info = deps.join("ng_gateway_sdk-1234567812345678.d");
    let selected = out.join("sdk_build_identity.rs");
    let alternate = other.join("sdk_build_identity.rs");
    for file in [&selected, &alternate, &lib] {
        fs::write(file, b"immutable")?;
    }
    let first = json!({"reason":"build-script-executed","package_id":"sdk","out_dir":other});
    let second = json!({"reason":"build-script-executed","package_id":"sdk","out_dir":out});
    let library = json!({"reason":"compiler-artifact","package_id":"sdk","manifest_path":sdk.join("Cargo.toml"),
        "filenames":[lib],"profile":{"test":false},"target":{"kind":["lib"],"name":"ng_gateway_sdk","src_path":source}});
    let mut events = vec![first, second, library.clone()];
    let valid = format!(
        "{}: ng-gateway-sdk/src/lib.rs {}\n",
        info.display(),
        selected.display()
    );
    fs::write(&info, &valid)?;
    assert_eq!(generated(&root, &build, &events)?[0].output, selected);
    for invalid in [
        valid.replace("ng-gateway-sdk/src/lib.rs", "shadow.rs"),
        format!("{} {}\n", valid.trim_end(), alternate.display()),
        format!(
            "{}: ng-gateway-sdk/src/lib.rs\n\n{}:\n",
            info.display(),
            selected.display()
        ),
        valid.replace("ng_gateway_sdk-1234567812345678.d", "other.d"),
    ] {
        fs::write(&info, invalid)?;
        assert!(generated(&root, &build, &events).is_err());
    }
    fs::write(&info, valid)?;
    events.push(library);
    assert!(generated(&root, &build, &events).is_err());
    events.pop();
    events[1]["package_id"] = json!("shadow");
    assert!(generated(&root, &build, &events).is_err());
    temp.close()?;
    Ok(())
}
