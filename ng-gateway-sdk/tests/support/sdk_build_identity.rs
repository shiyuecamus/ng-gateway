use super::*;
use std::error::Error as StdError;
#[cfg(unix)]
use std::os::unix::fs as unix_fs;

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
