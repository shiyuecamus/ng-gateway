//! Changes in meaning, paths and execution modes must not be hidden by file extensions.
use super::{
    forwarding::{Package, Review},
    source::{check, checked_upstream, reference, script_name},
    Retired,
};
use anyhow::Result as AnyhowResult;
use std::{
    fs,
    io::{Cursor, Write},
    os::unix::fs::symlink,
    path::Path,
};
use zip::{write::SimpleFileOptions, ZipWriter};

#[test]
fn entry_points_aliases_and_embedded_interpreters_are_rejected() -> AnyhowResult<()> {
    for suffix in ["py", "pyw", "pyz", "pyi", "pyc", "pyo", "PY"] {
        assert!(script_name(Path::new(&format!("path/generator.{suffix}"))));
    }
    for (name, code) in [
        ("tools/task", "#!/usr/bin/env -S python3 -IB\nprint(4)\n"),
        (
            "internal/task.sh",
            "#!/bin/sh\nexec /usr/bin/python3 -B file\n",
        ),
        ("internal/task.js", "spawnSync('py' + 'thon', ['-c', data])"),
        (
            "internal/task.js",
            "await fetch('http://localhost:4141/verify/evaluate')",
        ),
        ("tools/task", "from os import environ\nprint(environ)"),
        ("scripts/wrapper.sh", "exec cargo xtask verify evaluate"),
        ("Cargo.toml", "[dependencies]\npyo3 = '0.24'"),
        (
            "pipeline.yml",
            "run: ln -s /usr/bin/python /tmp/p && /tmp/p -m zipapp",
        ),
        (
            "src/build.rs",
            "fn main(){std::process::Command::new(concat!(\"py\",\"thon3\")).spawn();}",
        ),
        (
            "src/build.rs",
            "fn main(){std::process::Command::new(\"\\x70ython\").spawn();}",
        ),
        (
            "src/build.rs",
            "fn main(){std::fs::write(\"run\",b\"#!/usr/bin/python3\\n\");}",
        ),
        ("src/load.rs", "fn load(){dynamic(\"libpython3.13.so\");}"),
        ("source.c", "extern int Py_Initialize(void);"),
        ("src/verify.rs", "fn run(){run_verifier(\"hidden\", &[]);}"),
        (
            "src/helper.rs",
            "fn f(){std::process::Command::new(\"pypy3\").spawn();}",
        ),
        ("tools/task", "import sys\ndef run():\n  return sys.argv\n"),
    ] {
        assert!(
            check(name, code.as_bytes(), false).is_err(),
            "Unexpectedly accepted {name} {code}"
        );
    }
    check(
        "src/build.rs",
        b"// A Python-independent historical value\nfn main(){}",
        false,
    )?;
    check("src/new.rs", b"pub fn hello(){}\n", false)?;
    check(
        "ng-gateway-xtask/src/example.rs",
        b"//! Python is excluded.\npub fn owner(){}\n",
        false,
    )?;
    assert!(check(
        "ng-gateway-xtask/src/example.rs",
        br#"#[doc=include_str!("foreign.py")] fn indirect(){}"#,
        false
    )
    .is_err());
    Ok(())
}

#[test]
fn aliases_generated_imports_and_redirected_files_do_not_count_as_removal() -> AnyhowResult<()> {
    for code in [
        "pub use owner::{Gate as Name};",
        "pub(crate) use owner::Case;",
        "macro_rules! relay { () => { pub(super) use old::Case; } } relay!();",
        "macro_rules! visible { ($a:ident) => { pub use old::$a; } } visible!(Gate);",
    ] {
        assert!(
            check("ng-gateway-xtask/src/boundary.rs", code.as_bytes(), false).is_err(),
            "{code}"
        );
    }
    check(
        "ng-gateway-xtask/src/boundary.rs",
        b"use owner::Case; const DESCRIPTION:&str=\"pub use owner::Gate;\";",
        false,
    )?;
    let temp = tempfile::tempdir()?;
    let base = temp.path().canonicalize()?;
    let service = base.join("real");
    fs::write(&service, b"fixture")?;
    let link = base.join("redirect");
    symlink(&service, &link)?;
    assert!(reference(&link).is_err());
    let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
    zip.start_file("__main__.py", SimpleFileOptions::default())?;
    zip.write_all(b"print(1)")?;
    let payload = zip.finish()?.into_inner();
    assert!(check("tools/assets.bin", &payload, false).is_err());
    let mut embedded = b"#!/bin/sh\n".to_vec();
    embedded.extend(payload);
    assert!(check("tools/run", &embedded, true).is_err());
    Ok(())
}

#[test]
fn an_approved_owner_does_not_register_a_second_command() -> AnyhowResult<()> {
    let mut admitted = Vec::new();
    for (name, code) in [
        (
            "ng-gateway-xtask/src/verify/peers/runtime/mod.rs",
            r#"fn extra(){ Command::new(concat!("pyt","hon3")).arg("-c").status(); }"#,
        ),
        (
            "ng-gateway-xtask/src/verify/peers/mod.rs",
            r#"const EXTRA:&str="fixtures/unregistered.py";"#,
        ),
        (
            "tests/support/src/peer.rs",
            r#"fn test(){ Command::new("pypy3").spawn(); }"#,
        ),
        (
            "ng-gateway-xtask/src/verify/isolation/unlisted.rs",
            r#"fn test(){ Command::new("python3").spawn(); }"#,
        ),
        (
            "ng-gateway-ui/apps/web-antd/tests/e2e/mc-kernel.spec.ts",
            r#"spawn(process.env.NG_MC_REFERENCE_PYTHON, ['-m','other']);"#,
        ),
        (
            "ng-gateway-ui/apps/web-antd/tests/e2e/broker-time-peer.ts",
            r#"execFile("python", ["other.py"]);"#,
        ),
        (
            "ng-gateway-ui/apps/web-antd/tests/e2e/fixtures/time-brokers.compose.yaml",
            "command: python3 other.py",
        ),
        (
            "ng-gateway-xtask/verification/isolation.Dockerfile",
            "COPY --from=control-interpreter /usr/local/bin/python3.13 /usr/bin/foreign",
        ),
        (
            "ng-gateway-xtask/src/verify/gateway/staging/tree.rs",
            r#"fn accept(relative:&str){if !relative.ends_with(".py"){Command::new("python").spawn();}}"#,
        ),
        ("scripts/new-task", "#!/usr/bin/env py\nprint(1)\n"),
    ] {
        if check(name, code.as_bytes(), false).is_ok() {
            admitted.push(name);
        }
    }
    assert!(admitted.is_empty(), "extra commands in {admitted:?}");
    Ok(())
}

#[test]
fn a_nested_archive_or_renamed_launcher_is_not_data() -> AnyhowResult<()> {
    let bundle = |name: &str, content: &[u8]| -> AnyhowResult<Vec<u8>> {
        let mut archive = ZipWriter::new(Cursor::new(Vec::new()));
        archive.start_file(name, SimpleFileOptions::default())?;
        archive.write_all(content)?;
        Ok(archive.finish()?.into_inner())
    };
    let cases = [
        bundle("generator", b"#!/bin/sh\nexec python3 transform\n")?,
        bundle("payload.bin", &bundle("other.py", b"print(1)")?)?,
        bundle(
            "module/build.rs",
            br#"fn main(){Command::new("python3").spawn();}"#,
        )?,
    ];
    for input in cases {
        assert!(
            check("fixture.zip", &input, false).is_err(),
            "Executable ZIP member not inspected"
        );
    }
    check(
        "fixture.zip",
        &bundle("data/sample.txt", b"safe input")?,
        false,
    )?;
    Ok(())
}

#[test]
fn an_untracked_program_cannot_borrow_an_upstream_directory() -> AnyhowResult<()> {
    let root = tempfile::tempdir()?;
    let base = root.path().canonicalize()?;
    let name = "third-party/h2/fixtures/private-launcher";
    let file = base.join(name);
    fs::create_dir_all(base.join("third-party/h2/fixtures"))?;
    fs::write(&file, b"#!/bin/sh\nexec python3 hidden\n")?;
    let retired = Retired {
        objects: Default::default(),
        hashes: Default::default(),
        sources: String::new(),
    };
    assert!(
        super::scan_file(&file, name, true, &retired, &Review::default()).is_err(),
        "foreign program accepted as a vendor source"
    );
    root.close()?;
    Ok(())
}

/// A registered interpreter step is not transferable to a core job or to the lifecycle matrix.
#[test]
fn workflow_reference_setup_cannot_escape_the_two_declared_audiences() -> AnyhowResult<()> {
    let file = ".github/workflows/check-build.yml";
    let source = fs::read_to_string(crate::workspace_root()?.join(file))?;
    let setup = "      - id: reference-runtime";
    let selector =
        r#"            echo "NG_GATEWAY_REFERENCE_PYTHON=${NG_GATEWAY_REFERENCE_PYTHON:?}""#;
    let probe =
        "trace_lane probe /usr/bin/env python3 --version >/data/probe/version 2>&1 || probe=$?";
    check(file, source.as_bytes(), false)?;
    let before="        if: matrix.suite != 'lifecycle'\n        with:\n          python-version: '3.13.13'";
    let reordered = source.replace(
        before,
        "        with: {python-version: '3.13.13'}\n        if: matrix.suite != 'lifecycle'",
    );
    assert_ne!(source, reordered);
    check(file, reordered.as_bytes(), false)?;
    for changed in [
        source.replace(setup, &format!("{setup}\n{setup}")),
        source.replace("if: matrix.suite != 'lifecycle'", "if: always()"),
        source.replace(
            "        id: reference-clients\n        if: matrix.suite != 'lifecycle'",
            "        id: reference-clients\n        if: always()",
        ),
        source.replace(
            "steps.reference-runtime.outputs.python-path",
            "steps.other.outputs.python-path",
        ),
        source.replace("python-version: '3.13.13'", "python-version: '3.13'"),
        source.replace("actions/setup-python@", "foreign/setup-python@"),
        source.replace(
            selector,
            &format!("{selector}\n            \"$NG_GATEWAY_REFERENCE_PYTHON\" --version"),
        ),
        source.replace(
            selector,
            "            echo \"NG_GATEWAY_REFERENCE_PYTHON=$(command -v python3.13)\"",
        ),
        source.replace(
            "          - suite: lifecycle",
            "          - suite: lifecycle\n            audience: browser",
        ),
        source.replace(
            "          - suite: delivery",
            "          - suite: unknown\n          - suite: delivery",
        ),
        source.replace(
            "            audience: browser",
            "            audience: delivery",
        ),
        source.replace("  system-qualification:\n", "  unregistered:\n"),
        source.replace("  isolation:\n", "  substitute:\n"),
        source.replace(probe, "trace_lane core /usr/bin/env python3 --version"),
        source.replacen(
            "    steps:\n",
            "    steps:\n      - run: \"py\\u0074hon3 --version\"\n",
            1,
        ),
        source.replacen(
            "    steps:\n",
            "    steps:\n      - run: |\n          from os import environ\n",
            1,
        ),
    ] {
        assert_ne!(changed, source);
        assert!(check(file, changed.as_bytes(), false).is_err());
    }
    Ok(())
}

#[test]
fn pulsar_owned_entry_settlement_retains_only_the_original_forwarders() -> AnyhowResult<()> {
    let root = crate::workspace_root()?;
    let file = "third-party/pulsar/src/consumer/mod.rs";
    let old = super::git(
        &root,
        &["cat-file", "blob", &format!("{}:{file}", super::BEFORE)],
    )?;
    let live = fs::read_to_string(root.join(file))?;
    assert!(old.contains("\\x"));
    assert!(live.contains("pub enum EntryDecision") && live.contains("pub async fn settle_entry("));
    assert_eq!(old.lines().filter(|s| s.starts_with("pub use ")).count(), 8);
    let mut package = Package::default();
    for input in [&old, &live] {
        assert_eq!(package.compare(file, &old, input, false)?, 9);
    }
    package.finish()?;
    let review = Review::capture(&root, &[file].into_iter().collect())?;
    checked_upstream(file, live.as_bytes(), false, &review)?;
    let mutated =
        format!("{live}\nfn retired(){{std::process::Command::new(\"python3\").spawn();}}");
    assert_eq!(package.compare(file, &old, &mutated, false)?, 9);
    let error = checked_upstream(file, mutated.as_bytes(), false, &review)
        .expect_err("A retired runtime in an otherwise reviewed source must fail");
    assert!(error
        .to_string()
        .contains("Unregistered Rust interpreter literal"));
    assert!(!review.admits("third-party/other/src/consumer/mod.rs", live.as_bytes()));
    Ok(())
}

#[test]
fn unchanged_spelling_does_not_authorize_a_different_upstream_definition() -> AnyhowResult<()> {
    let facade = "third-party/example/src/lib.rs";
    let owner = "third-party/example/src/owner.rs";
    let original = "mod owner; #[cfg(feature=\"io\")] pub use owner::{Event, Submit as Send};";
    let definition = "pub struct Event; pub struct Submit;";
    let mut accepted = Package::default();
    assert_eq!(
        accepted.compare(
            facade,
            original,
            &format!("// different offsets\n{original}\npub fn call(){{}}"),
            false
        )?,
        2
    );
    accepted.compare(
        owner,
        definition,
        "pub struct Event(u8); pub struct Submit;",
        false,
    )?;
    accepted.finish()?;
    for changed in [
        original.replace("owner::{","wrong::{"),
        original.replace("as Send","as Other"),
        original.replace("pub use","pub(crate) use"),
        original.replace("feature=\"io\"","feature=\"test\""),
        original.replace("mod owner;","#[path=\"other.rs\"] mod owner;"),
        original.replace("mod owner;","use other as owner;"),
        format!("mod moved {{ {original} }}"),
        format!("{original}\npub use owner::Event;"),
        format!("{original}\n{original}"),
        format!("{original}\nmacro_rules! echo {{ () => {{ pub use owner::Event; }} }} echo!();"),
        format!("{original}\nmacro_rules! echo {{ ($v:vis) => {{ $v use owner::Event; }} }} echo!(pub);"),
        format!("{original}\nunknown_export!(owner::Event);"),
        format!("{original}\nfn local() {{ pub use owner::Event; }}"),
        String::new(),
    ] {
        assert_ne!(changed, original);
        let mut package = Package::default();
        assert!(
            package.compare(facade, original, &changed, false).is_err(),
            "{changed}"
        );
    }
    for changed in [
        "pub type Event = other::Event; pub struct Submit;",
        "pub struct Event; pub(crate) struct Submit;",
        "#[cfg(unix)] pub struct Event; pub struct Submit;",
        "pub struct Submit;",
        "pub struct Event; pub struct Submit; pub struct Submit;",
    ] {
        let mut package = Package::default();
        package.compare(facade, original, original, false)?;
        package.compare(owner, definition, changed, false)?;
        assert!(package.finish().is_err(), "{changed}");
    }
    assert!(Package::default()
        .compare(facade, "", "pub use owner::Event;", false)
        .is_err());
    assert!(check(facade, b"pub use owner::Event;", false).is_err());
    Ok(())
}

#[test]
fn private_import_groups_cannot_replace_the_owner_of_a_retained_export() -> AnyhowResult<()> {
    let file = "third-party/example/src/lib.rs";
    let old = "use crate::scope::{provider, Other}; pub use provider::Event;";
    let mut scope = Package::default();
    scope.compare(file, old, &old.replace("Other", "Delivery, Other"), false)?;
    scope.finish()?;
    for replacement in [
        "use crate::other::{provider, Other}; pub use provider::Event;",
        "use crate::scope::Other; use replacement as provider; pub use provider::Event;",
        "use crate::scope::Other; use crate::redirect::*; pub use provider::Event;",
        "use crate::scope::Other; pub use provider::Event;",
    ] {
        let mut scope = Package::default();
        assert!(scope
            .compare(file, old, replacement, false)
            .and_then(|_| scope.finish())
            .is_err());
    }
    Ok(())
}
