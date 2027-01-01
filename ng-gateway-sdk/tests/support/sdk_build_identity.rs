use super::*;
use std::error::Error as StdError;
#[cfg(unix)]
use std::os::unix::fs as unix_fs;

#[test]
fn only_an_active_build_step_can_introduce_build_only_dependencies() -> BuildResult<()> {
    let roots = BTreeSet::from(["host".to_owned()]);
    let mut metadata = serde_json::json!({
        "packages":[
            {"id":"a","name":"host","version":"1","source":null,"targets":[{"kind":["bin"]}]},
            {"id":"b","name":"bridge","version":"1","source":null,"targets":[{"kind":["lib"]}]},
            {"id":"c","name":"tool","version":"1","source":null,"targets":[{"kind":["lib"]}]},
            {"id":"d","name":"leaf","version":"1","source":null,"targets":[{"kind":["lib"]}]}
        ],
        "resolve":{"nodes":[
            {"id":"a","deps":[{"pkg":"b","dep_kinds":[{"kind":null}]},{"pkg":"c","dep_kinds":[{"kind":"dev"}]}]},
            {"id":"b","deps":[{"pkg":"c","dep_kinds":[{"kind":"build"}]}]},
            {"id":"c","deps":[{"pkg":"d","dep_kinds":[{"kind":null}]}]},
            {"id":"d","deps":[]}
        ]}
    });
    let tree = "0|host v1|\n1|bridge v1|\n2|tool v1|\n3|leaf v1|\n1|tool v1| (*)\n";
    let live = |meta: &Value| -> BuildResult<Vec<String>> {
        let mut graph = Selection::from_tree(meta, &roots, tree)?;
        graph.retain_buildable(meta, &roots)?;
        Ok(graph.packages.into_keys().collect())
    };
    let minimal = live(&metadata)?;
    assert_eq!(minimal, ["bridge@1#workspace", "host@1#workspace"]);
    metadata["resolve"]["nodes"][0]["deps"][1]["dep_kinds"][0]["kind"] = Value::Null;
    let shared = live(&metadata)?;
    assert_eq!(shared.len(), 4);
    metadata["resolve"]["nodes"][0]["deps"][1]["dep_kinds"][0]["kind"] = Value::from("dev");
    metadata["packages"][1]["targets"][0]["kind"] = serde_json::json!(["custom-build"]);
    assert_eq!(live(&metadata)?, shared);
    Ok(())
}

#[test]
fn product_graph_rejects_ambiguous_packages_and_missing_build_roles() -> BuildResult<()> {
    let metadata = serde_json::json!({"packages":[
        {"id":"host","name":"gateway","version":"1","source":null},
        {"id":"local","name":"codec","version":"2","source":null}
    ]});
    let roots = BTreeSet::from(["gateway".to_owned()]);
    let tree = "0|gateway v1 (/checkout)|\n1|codec v2 (/checkout/codec)|float,wire\n";
    let selected = Selection::from_tree(&metadata, &roots, tree)?.compiler_selection()?;
    let relocated = tree
        .replace("/checkout", "/other workspace")
        .replace("float,wire", "wire,float");
    assert_eq!(
        selected,
        Selection::from_tree(&metadata, &roots, &relocated)?.compiler_selection()?
    );
    for invalid in [
        tree.replace("1|codec", "2|codec"),
        tree.replace("float,wire", "wire,wire"),
        format!("{tree}0|gateway v1|\n"),
    ] {
        assert!(Selection::from_tree(&metadata, &roots, &invalid).is_err());
    }
    let missing = BTreeSet::from(["gateway".to_owned(), "codec".to_owned()]);
    assert!(Selection::from_tree(&metadata, &missing, tree).is_err());
    let mut foreign = metadata;
    foreign["packages"]
        .as_array_mut()
        .ok_or("fixture packages")?
        .push(serde_json::json!({
            "id":"remote","name":"codec","version":"2","source":"registry+other"
        }));
    assert!(Selection::from_tree(&foreign, &roots, tree).is_err());
    Ok(())
}

#[test]
fn product_selection_keeps_generators_and_ignores_unselected_test_dependencies() -> BuildResult<()>
{
    let metadata = serde_json::json!({"packages":[
        {"id":"host","name":"gateway","version":"1","source":null},
        {"id":"generator","name":"compile-schema","version":"2","source":null},
        {"id":"helper","name":"verification","version":"3","source":null},
        {"id":"engine","name":"engine","version":"4","source":"registry+unit"}
    ]});
    let roots = BTreeSet::from(["gateway".to_owned()]);
    let tree = "0|gateway v1 (/app)|\n1|compile-schema v2 (/generator)|\n2|engine v4|schema\n";
    let lock = format!(
        r#"version=4
[[package]]
name="gateway"
version="1"
[[package]]
name="compile-schema"
version="2"
[[package]]
name="verification"
version="3"
[[package]]
name="engine"
version="4"
source="registry+unit"
checksum="{}"
"#,
        "a".repeat(64)
    );
    let graph = Selection::from_tree(&metadata, &roots, tree)?;
    assert!(graph.packages.contains_key("compile-schema@2#workspace"));
    assert!(!graph.packages.contains_key("verification@3#workspace"));
    let build = |tree: &str, lock: &str, tool: &str, generator: &str| -> BuildResult<String> {
        let selected = Selection::from_tree(&metadata, &roots, tree)?;
        let mut fields=BTreeMap::from([
            ("package/workspace/Cargo.toml".into(),format!("[workspace]\nmembers=['gateway','{tool}']\n[workspace.dependencies]\n{tool}='3'\nengine='4'").into_bytes()),
            ("package/workspace/Cargo.lock".into(),lock.as_bytes().to_vec()),
            ("package/compiled-sdk/Cargo.toml".into(),b"[package]\nname='sdk'".to_vec()),
            ("package/gateway@1#workspace/Cargo.toml".into(),format!("[dev-dependencies]\n{tool}='3'").into_bytes()),
            ("package/compile-schema@2#workspace/Cargo.toml".into(),b"[package]\nname='compile-schema'".to_vec()),
            ("package/compile-schema@2#workspace/src/lib.rs".into(),generator.as_bytes().to_vec()),
        ]);
        selected.bind(&mut fields)?;
        Ok(fingerprint(&fields))
    };
    let control = build(tree, &lock, "verification", "first")?;
    assert_eq!(
        control,
        build(
            tree,
            &lock.replace("verification", "other"),
            "other",
            "first"
        )?
    );
    assert_ne!(control, build(tree, &lock, "verification", "second")?);
    assert_ne!(
        control,
        build(
            &tree.replace("|schema", "|extra,schema"),
            &lock,
            "verification",
            "first"
        )?
    );
    assert_ne!(
        control,
        build(
            &tree.replace("2|engine", "1|engine"),
            &lock,
            "verification",
            "first"
        )?
    );
    assert_ne!(
        control,
        build(
            tree,
            &lock.replace(&"a".repeat(64), &"b".repeat(64)),
            "verification",
            "first"
        )?
    );
    assert!(build(
        tree,
        &lock.replace("compile-schema", "unbound"),
        "verification",
        "first"
    )
    .is_err());
    for invalid in [
        tree.replace("2|engine", "3|engine"),
        tree.replace("gateway", "unknown"),
        tree.repeat(2),
    ] {
        assert!(Selection::from_tree(&metadata, &roots, &invalid).is_err());
    }
    Ok(())
}

/// Preserve domain framing and lowercase output across digest representation changes.
#[test]
fn fingerprint_matches_independent_utf8_binary_vector() {
    let fields = BTreeMap::from([
        ("binary".to_owned(), vec![0, 255, 10]),
        ("name".to_owned(), "Ω:source".as_bytes().to_vec()),
    ]);
    // Independently derived with Python hashlib and explicit eight-byte big-endian lengths.
    assert_eq!(
        fingerprint(&fields),
        "f218a0601a1f0c1e2219dc2b951d37000b6c53714109b933c0f8a2eda30e17be"
    );
}

/// Local package declarations gather arbitrary include roots and reject misspelled contracts.
#[test]
fn local_custom_inputs_bind_exact_files_environment_and_mandatory_paths() -> BuildResult<()> {
    let root = tempfile::tempdir()?;
    let output = tempfile::tempdir()?;
    fs::create_dir_all(root.path().join("native/include"))?;
    let header = root.path().join("native/include/custom.h");
    fs::write(&header, b"native-v1")?;
    let declaration = serde_json::json!({"inputs":["native/include"],"env":["EXACT_CUSTOM_CC"]});
    let collect = |declaration: &Value, value: Option<String>| {
        let mut fields = BTreeMap::new();
        let mut watched = BTreeSet::new();
        let mut environment = BTreeSet::new();
        CustomInputs {
            root: root.path(),
            declaration,
            scope: "local-fixture",
            output: output.path(),
        }
        .collect(&mut fields, &mut watched, &mut environment, &mut |_| {
            Ok(value.clone())
        })?;
        Ok::<_, Box<dyn StdError>>((fields, watched, environment))
    };
    let (first, watched, environment) = collect(&declaration, None)?;
    assert!(watched.contains(&header) && watched.contains(&root.path().join("native/include")));
    assert!(environment.contains("EXACT_CUSTOM_CC"));
    let (changed_environment, _, _) = collect(&declaration, Some("different-compiler".into()))?;
    assert_ne!(fingerprint(&first), fingerprint(&changed_environment));
    fs::write(&header, b"native-v2")?;
    assert_ne!(
        fingerprint(&first),
        fingerprint(&collect(&declaration, None)?.0)
    );
    for invalid in [
        serde_json::json!({"inputs":["missing"],"env":[]}),
        serde_json::json!({"inputs":[],"env":[],"environ":[]}),
        serde_json::json!({"inputs":[]}),
        serde_json::json!({"inputs":["native/include","native/include"],"env":[]}),
        serde_json::json!({"inputs":["../escape"],"env":[]}),
    ] {
        assert!(collect(&invalid, None).is_err());
    }
    fs::remove_file(&header)?;
    assert_ne!(
        fingerprint(&first),
        fingerprint(&collect(&declaration, None)?.0)
    );
    Ok(())
}

/// Global input absence, empty content and changed values each produce a distinct cohort.
#[test]
fn declared_environment_preserves_absence_and_order_without_logging_values() -> BuildResult<()> {
    let declarations = serde_json::json!(["CUSTOM_NATIVE_FLAGS", "CC"]);
    let mut rows = Vec::new();
    for value in [None, Some(String::new()), Some("-DCHANGED=1".into())] {
        let mut fields = BTreeMap::new();
        let mut watched = BTreeSet::new();
        collect_environment(&declarations, &mut fields, &mut watched, &mut |_| {
            Ok(value.clone())
        })?;
        assert_eq!(
            watched,
            BTreeSet::from(["CC".to_owned(), "CUSTOM_NATIVE_FLAGS".to_owned()])
        );
        let mut reordered = BTreeMap::new();
        collect_environment(
            &serde_json::json!(["CC", "CUSTOM_NATIVE_FLAGS"]),
            &mut reordered,
            &mut BTreeSet::new(),
            &mut |_| Ok(value.clone()),
        )?;
        assert_eq!(fields, reordered);
        rows.push(fingerprint(&fields));
    }
    assert_ne!(rows[0], rows[1]);
    assert_ne!(rows[1], rows[2]);
    for declaration in [
        Value::Null,
        serde_json::json!(["CC", "CC"]),
        serde_json::json!(["OUT_DIR"]),
        serde_json::json!(["CARGO_FEATURE_FAKE"]),
        serde_json::json!(["DEP_FAKE"]),
        serde_json::json!(["BAD\nNAME"]),
        serde_json::json!(["1BAD"]),
    ] {
        let mut fields = BTreeMap::new();
        let mut watched = BTreeSet::new();
        let result =
            collect_environment(&declaration, &mut fields, &mut watched, &mut |_| Ok(None));
        assert!(result.is_err());
        assert!(fields.is_empty() && watched.is_empty());
    }
    Ok(())
}

/// Neither parent symlinks nor lexical escapes may hide external native inputs.
#[cfg(unix)]
#[test]
fn declared_input_parent_symlinks_escapes_and_output_files_fail_before_read() -> BuildResult<()> {
    let root = tempfile::tempdir()?;
    let external = tempfile::tempdir()?;
    let output = tempfile::tempdir()?;
    fs::write(external.path().join("header.h"), b"outside")?;
    unix_fs::symlink(external.path(), root.path().join("native"))?;
    for path in [
        root.path().join("native/header.h"),
        root.path().join("../header.h"),
    ] {
        let mut fields = BTreeMap::new();
        let mut watched = BTreeSet::new();
        assert!(collect_input(
            root.path(),
            &path,
            "fixture",
            output.path(),
            &mut fields,
            &mut watched
        )
        .is_err());
        assert!(fields.is_empty() && watched.is_empty());
    }
    let output_file = output.path().join("generated.h");
    fs::write(&output_file, b"output")?;
    let mut fields = BTreeMap::new();
    let mut watched = BTreeSet::new();
    assert!(collect_input(
        output.path(),
        &output_file,
        "fixture",
        output.path(),
        &mut fields,
        &mut watched
    )
    .is_err());
    assert!(fields.is_empty() && watched.is_empty());
    fs::create_dir(root.path().join("ordinary"))?;
    let input = root.path().join("ordinary/header.h");
    fs::write(&input, b"native-original")?;
    collect_input(
        root.path(),
        &input,
        "fixture",
        output.path(),
        &mut fields,
        &mut watched,
    )?;
    let initial = fingerprint(&fields);
    fs::write(&input, b"native-change")?;
    let mut changed = BTreeMap::new();
    collect_input(
        root.path(),
        &input,
        "fixture",
        output.path(),
        &mut changed,
        &mut watched,
    )?;
    assert_ne!(initial, fingerprint(&changed));
    assert!(watched.contains(&input));
    Ok(())
}

#[test]
fn target_execution_paths_do_not_invalidate_compiled_images() -> BuildResult<()> {
    let bind = |settings: &[(&str, &str)]| -> BuildResult<_> {
        let mut fields = BTreeMap::new();
        let mut watched = BTreeSet::new();
        collect_compiler_environment(
            settings.iter().map(|&(k, v)| (k.into(), v.into())),
            &mut fields,
            &mut watched,
        )?;
        Ok((fingerprint(&fields), watched))
    };
    let baseline = bind(&[])?;
    for runner in [
        "CARGO_TARGET_AARCH64_APPLE_DARWIN_RUNNER",
        "CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUNNER",
    ] {
        for path in ["", "/one/observe", "/two/observe"] {
            assert_eq!(bind(&[(runner, path)])?, baseline);
        }
    }
    for input in [
        "CARGO_TARGET_AARCH64_APPLE_DARWIN_LINKER",
        "CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS",
        "CARGO_CFG_TARGET_FEATURE",
        "CARGO_FEATURE_RUNNER",
        "CARGO_PROFILE_RELEASE_LTO",
        "RUSTC_WORKSPACE_WRAPPER",
    ] {
        let (first, watched) = bind(&[(input, "a")])?;
        assert!(watched.contains(input));
        assert_ne!(first, baseline.0);
        assert_ne!(first, bind(&[(input, "b")])?.0);
    }
    Ok(())
}

#[test]
fn identity_is_order_independent_but_distinguishes_build_conditions() {
    let baseline = BTreeMap::from([
        ("source/sdk".to_owned(), b"source-v1".to_vec()),
        ("lock".to_owned(), b"lock-v1".to_vec()),
        ("rustc".to_owned(), b"rustc-v1".to_vec()),
        ("target".to_owned(), b"aarch64-linux".to_vec()),
        ("features/serde".to_owned(), b"derive,rc".to_vec()),
        ("flags".to_owned(), b"panic=unwind".to_vec()),
    ]);
    let original = fingerprint(&baseline);
    let reordered = baseline
        .iter()
        .rev()
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    assert_eq!(original, fingerprint(&reordered));
    for key in baseline.keys() {
        let mut changed = baseline.clone();
        changed.insert(key.clone(), b"different".to_vec());
        assert_ne!(original, fingerprint(&changed), "identity ignored {key}");
    }
}

#[test]
fn embedded_include_graph_changes_are_hashed_and_watched() -> BuildResult<()> {
    let directory = tempfile::tempdir()?;
    let assets = directory.path().join("assets/nsd/2017B5");
    fs::create_dir_all(&assets)?;
    let schema = assets.join("NSD.xsd");
    let include = assets.join("IECCopyright.xsd");
    fs::write(&schema, b"schema-v1")?;
    fs::write(&include, b"include-v1")?;
    let mut baseline = BTreeMap::new();
    let mut watched = BTreeSet::new();
    collect_sources(
        directory.path(),
        &directory.path().join("assets"),
        "protocol",
        &mut baseline,
        &mut watched,
    )?;
    assert!(watched.contains(&schema) && watched.contains(&include));
    let initial = fingerprint(&baseline);
    fs::write(&include, b"include-v2")?;
    let mut changed = BTreeMap::new();
    collect_sources(
        directory.path(),
        &directory.path().join("assets"),
        "protocol",
        &mut changed,
        &mut watched,
    )?;
    assert_ne!(fingerprint(&changed), initial);
    fs::remove_file(&include)?;
    changed.clear();
    collect_sources(
        directory.path(),
        &directory.path().join("assets"),
        "protocol",
        &mut changed,
        &mut watched,
    )?;
    assert_ne!(fingerprint(&changed), initial);
    assert!(!changed.contains_key("package/protocol/assets/nsd/2017B5/IECCopyright.xsd"));
    Ok(())
}

#[test]
fn absent_optional_roots_are_covered_by_existing_parent_and_never_emitted() -> BuildResult<()> {
    let directory = tempfile::tempdir()?;
    let output = tempfile::tempdir()?;
    let mut fields = BTreeMap::new();
    let mut watched = BTreeSet::new();
    watch_directory(directory.path(), output.path(), &mut watched)?;
    let assets = directory.path().join("assets");
    collect_sources(
        directory.path(),
        &assets,
        "package",
        &mut fields,
        &mut watched,
    )?;
    assert_eq!(watched, BTreeSet::from([directory.path().to_path_buf()]));
    let absent = fingerprint(&fields);
    fs::create_dir(&assets)?;
    fs::write(assets.join("schema.xsd"), b"original")?;
    collect_sources(
        directory.path(),
        &assets,
        "package",
        &mut fields,
        &mut watched,
    )?;
    assert_ne!(absent, fingerprint(&fields));
    fs::remove_dir_all(&assets)?;
    fields.clear();
    watched.clear();
    watch_directory(directory.path(), output.path(), &mut watched)?;
    collect_sources(
        directory.path(),
        &assets,
        "package",
        &mut fields,
        &mut watched,
    )?;
    assert_eq!(absent, fingerprint(&fields));
    assert!(watched.iter().all(|path| path.exists()));
    Ok(())
}

#[test]
fn output_roots_and_missing_mandatory_inputs_fail_closed() -> BuildResult<()> {
    let directory = tempfile::tempdir()?;
    let output = directory.path().join("target/build/output");
    fs::create_dir_all(&output)?;
    let mut watched = BTreeSet::new();
    let error = watch_directory(directory.path(), &output, &mut watched)
        .err()
        .ok_or("output-containing root was accepted")?;
    assert!(error.to_string().contains("Cargo output must be outside"));
    assert!(watched.is_empty());
    let mut fields = BTreeMap::new();
    let result = collect_input(
        directory.path(),
        &directory.path().join("missing"),
        "workspace",
        &output,
        &mut fields,
        &mut watched,
    );
    assert!(result.is_err());
    assert!(fields.is_empty() && watched.is_empty());
    Ok(())
}

#[cfg(unix)]
#[test]
fn symlinked_optional_roots_and_direct_inputs_are_rejected() -> BuildResult<()> {
    let directory = tempfile::tempdir()?;
    let external = tempfile::tempdir()?;
    let output = tempfile::tempdir()?;
    let mut watched = BTreeSet::new();
    let mut fields = BTreeMap::new();
    fs::write(external.path().join("schema.xsd"), b"schema")?;
    let assets = directory.path().join("assets");
    unix_fs::symlink(external.path(), &assets)?;
    assert!(collect_sources(
        directory.path(),
        &assets,
        "package",
        &mut fields,
        &mut watched
    )
    .is_err());
    let support = directory.path().join("build_identity.rs");
    unix_fs::symlink(external.path().join("schema.xsd"), &support)?;
    assert!(collect_input(
        directory.path(),
        &support,
        "package",
        output.path(),
        &mut fields,
        &mut watched
    )
    .is_err());
    assert!(fields.is_empty() && watched.is_empty());
    Ok(())
}

/// A changed verification input cannot invalidate the ordinary ABI cohort.
/// Conversely a body reached through an ordinary alias stays a product input.
#[test]
fn conditional_modules_and_inline_tests_have_distinct_originals() -> BuildResult<()> {
    let source = r###"
        //! 工程
        pub const PRODUCT: &str = "#[cfg(test)]";
        #[cfg(any(test, ng_measurement))]
        mod counters;
        #[cfg(all(test, target_os = "macos"))]
        mod checks;
        #[cfg(test)]
        mod cases {
            #[test]
            fn example() { assert_ne!(super::PRODUCT, "坏"); }
        }
        #[cfg(any(test, feature = "normal"))]
        mod shared;
        #[cfg(test)]
        mod by_path;
        #[cfg_attr(feature = "alias", path = "by_path.rs")]
        mod alternate;
        #[cfg(test)]
        #[path = "shared.rs"]
        mod checks_too;
        #[cfg(not(test))]
        fn active() {}
    "###;
    let inspect =
        |body: &str, counters: &[u8], checks: &[u8], shared: &[u8], measured| -> BuildResult<_> {
            let files = BTreeMap::from([
                (PathBuf::from("src/lib.rs"), body.as_bytes()),
                (PathBuf::from("src/counters.rs"), counters),
                (
                    PathBuf::from("src/checks/mod.rs"),
                    b"mod fixture;".as_slice(),
                ),
                (PathBuf::from("src/checks/fixture.rs"), checks),
                (PathBuf::from("src/shared.rs"), shared),
                (PathBuf::from("src/by_path.rs"), shared),
            ]);
            let mut product = BTreeMap::new();
            let mut methods = BTreeMap::new();
            source_roles::partition(&files, measured, |path, image, method| {
                if let Some(value) = image {
                    product.insert(path.to_path_buf(), value);
                }
                if let Some(value) = method {
                    methods.insert(path.to_path_buf(), value);
                }
            })?;
            Ok((product, methods))
        };
    let base = b"fn baseline() {}";
    let next = b"fn changed() {}";
    let ordinary = inspect(source, base, base, base, false)?;
    assert_eq!(
        ordinary.0.keys().map(PathBuf::as_path).collect::<Vec<_>>(),
        [
            Path::new("src/by_path.rs"),
            Path::new("src/lib.rs"),
            Path::new("src/shared.rs")
        ]
    );
    for variant in [
        inspect(source, next, base, base, false)?,
        inspect(source, base, next, base, false)?,
        inspect(&source.replace("坏", "已改"), base, base, base, false)?,
    ] {
        assert_eq!(variant.0, ordinary.0);
        assert_ne!(variant.1, ordinary.1);
    }
    for changed in [
        inspect(source, base, base, next, false)?,
        inspect(
            &source.replace("fn active()", "fn other()"),
            base,
            base,
            base,
            false,
        )?,
        inspect(
            &source.replace("\"#[cfg(test)]\"", "\"changed\""),
            base,
            base,
            base,
            false,
        )?,
        inspect(
            &source.replace("any(test, ng_measurement)", "any(test, feature=\"normal\")"),
            base,
            base,
            base,
            false,
        )?,
    ] {
        assert_ne!(changed.0, ordinary.0);
    }
    let measured = inspect(source, base, base, base, true)?;
    assert!(measured.0.contains_key(Path::new("src/counters.rs")));
    assert_ne!(measured.0, inspect(source, next, base, base, true)?.0);
    assert_eq!(measured.0, inspect(source, base, next, base, true)?.0);
    Ok(())
}

#[test]
fn included_bytes_and_unknown_owners_cannot_be_masked_by_test_declarations() -> BuildResult<()> {
    let source = br#"
        #[cfg(test)]
        mod sample;
        const BYTES: &[u8] = include_bytes!("./sample.rs");
    "#;
    let project = |sample: &[u8]| -> BuildResult<_> {
        let files = BTreeMap::from([
            (PathBuf::from("src/lib.rs"), source.as_slice()),
            (PathBuf::from("src/sample.rs"), sample),
            (
                PathBuf::from("src/orphan.rs"),
                b"fn original(){}".as_slice(),
            ),
        ]);
        let mut retained = BTreeMap::new();
        source_roles::partition(&files, false, |path, image, _| {
            if let Some(value) = image {
                retained.insert(path.to_owned(), value);
            }
        })?;
        Ok(retained)
    };
    let original = project(b"#[cfg(test)] fn only() {}")?;
    assert_eq!(original.len(), 3);
    assert_ne!(original, project(b"#[cfg(test)] fn other() {}")?);
    assert!(project(b"mod broken {").is_err());
    Ok(())
}
