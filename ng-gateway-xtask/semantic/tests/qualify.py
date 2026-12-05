#!/usr/bin/env python3
"""Exercise the semantic process against a separately compiled Cargo fixture."""
import argparse
import json
import os
import re
import subprocess
import sys
import tempfile
from pathlib import Path

BASE = Path(__file__).resolve().parent / "fixtures"
ROOT = BASE.parents[3]
POLICY = ROOT / "ng-gateway-xtask/tests/fixtures/policy"
sys.path.insert(0, str(ROOT / "ng-gateway-xtask/verification"))

from fixture_inputs import materialize


def query(source, token, kind):
    """Specify the real UTF-8 byte range selected by the caller."""
    text = token.encode()
    start = source.rindex(text)
    return {"kind": kind, "span": {"start": start, "end": start + len(text)}}


def function_query(source, name, associated, visibility="pub "):
    """Select an independent fixture function on its authored item boundary."""
    indentation = "    " if associated else ""
    start = source.rindex(f"{visibility}fn {name}".encode())
    close = f"\n{indentation}}}".encode()
    end = source.index(close, start) + len(close)
    return {"kind": "inspect_function_body", "span": {"start": start, "end": end}}


def invoke(binary, request, env):
    """Collect both real outputs while bounding the process lifetime."""
    return subprocess.run([binary], input=json.dumps(request).encode(), capture_output=True,
                          check=False, timeout=180, env=env)


def cargo_output(workspace, env, *arguments):
    """Collect Cargo diagnostics separately from its actual terminal status."""
    return subprocess.run(["cargo", *arguments], cwd=workspace, env=env,
                          capture_output=True, check=False, timeout=85)


def require_diagnostic(compilation, code, primary_text):
    """Require a specific Rust error with its primary source evidence."""
    assert compilation.returncode != 0
    messages = (event["message"] for line in compilation.stdout.splitlines()
                if (event := json.loads(line)).get("reason") == "compiler-message")
    assert any((message["code"] or {}).get("code") == code
               and message["level"] == "error"
               and any(primary_text in line["text"] for span in message["spans"] if span["is_primary"]
                       for line in span["text"]) for message in messages), (code, compilation.stdout)


def verify_cross_target(binary, workspace, env, target):
    """Compare selected target cfg and physical source ownership with a real Cargo check."""
    subprocess.run([
        "cargo", "check", "--locked", "--offline", "--workspace", "--all-targets", "--target", target,
    ], cwd=workspace, env=env, check=True, timeout=150)
    platform = subprocess.check_output(["rustc", "--print", "cfg", "--target", target], cwd=workspace, text=True, env=env)
    target_cfg = {
        key: json.loads(value) for line in platform.splitlines() if "=" in line
        for key, value in (line.split("=", 1),) if key in ("target_arch", "target_os")
    }
    query = {"workspace": str(workspace), "target": target, "all_targets": True, "files": [
        {"file": "consumer/src/lib.rs", "queries": [{"kind": "crate_modules"}]},
        {"file": "consumer/src/compile_unit.rs", "queries": [{"kind": "module_contexts"}]},
    ]}
    outcome = invoke(binary, query, env)
    assert outcome.returncode == 0, outcome.stderr.decode()
    compiled = json.loads(outcome.stdout)
    assert compiled["target"] == target and compiled["all_targets"] is True
    library, shared = [row["results"][0] for row in compiled["files"]]
    assert (["linux_target_only"] in [row["segments"] for row in library["modules"]]) == (
        target_cfg["target_os"] == "linux"
    )
    contexts = {Path(row["crate_root"]).relative_to(workspace).as_posix(): row for row in shared["contexts"]}
    assert set(contexts) == {"consumer/src/lib.rs", "consumer/tests/reuse_source.rs"}, contexts
    assert contexts["consumer/src/lib.rs"]["segments"] == ["compile_unit"]
    assert contexts["consumer/tests/reuse_source.rs"]["segments"] == ["inside_integration"]
    assert all(row["cfg_values"][key] == [value] for row in contexts.values()
               for key, value in target_cfg.items()), contexts
    print(f"{target} Cargo check --all-targets and independent test/production source contexts passed")


def verify_import_origins(binary, workspace, env):
    """Check each exact star token against Cargo's two independently compiled target kinds."""
    templates = POLICY / "RS003/source_origins"
    expected = json.loads((templates / "expected.json").read_bytes())
    materialize(templates, workspace)

    def cargo(*args, **kwargs):
        return subprocess.run(["cargo", *args], cwd=workspace, env=env, check=True, timeout=85, **kwargs)

    cargo("generate-lockfile", "--offline")
    metadata = json.loads(cargo("metadata", "--locked", "--offline", "--no-deps", "--format-version=1",
                                stdout=subprocess.PIPE).stdout)
    targets = {Path(row["src_path"]).relative_to(workspace).as_posix(): row["kind"]
               for package in metadata["packages"] for row in package["targets"]}
    assert targets == expected["cargo_targets"], targets
    for mode, harness, features in (("normal", False, []), ("harness", True, []),
                                    ("alternate_harness", True, ["alternate"])):
        if harness:
            args = ["test", "--locked", "--offline", "--all-targets"]
        else:
            args = ["check", "--locked", "--offline", "--lib"]
        if features:
            args.extend(["--features", ",".join(features)])
        cargo(*args)
        expected_files = expected[mode]
        inputs = {"workspace": str(workspace), "all_targets": harness, "test_cfg": harness,
                  "features": features, "files": [
                      {"file": file, "queries": [{"kind": "authored_import_globs"}]}
                      for file in expected_files
                  ]}
        outcome = invoke(binary, inputs, env)
        assert outcome.returncode == 0, outcome.stderr.decode()
        report = json.loads(outcome.stdout)
        assert report["test_cfg"] is harness and report["features"] == features
        files = {}
        for result in report["files"]:
            file = result["file"]
            source = (workspace / file).read_bytes()
            import_results, = result["results"]
            assert import_results["kind"] == "authored_import_globs"
            contexts = {}
            for context in import_results["contexts"]:
                crate_root = Path(context["crate_root"]).relative_to(workspace).as_posix()
                if not harness and targets[crate_root] == ["test"]:
                    continue
                assert crate_root not in contexts
                assert ("test" in context["cfg_flags"]) is harness
                assert context["cfg_values"].get("feature", []) == features
                for glob in context["globs"]:
                    span = glob["span"]
                    assert source[span["start"]:span["end"]] == b"*"
                contexts[crate_root] = context["globs"]
            files[file] = contexts
        assert files == expected_files, (mode, files)

    inactive = invoke(binary, {"workspace": str(workspace), "files": [
        {"file": "src/test_helpers.rs", "queries": [{"kind": "authored_import_globs"}]}
    ]}, env)
    assert inactive.returncode != 0 and b"no module in the selected Cargo graph" in inactive.stderr
    file = "src/lib.rs"
    expansion = invoke(binary, {"workspace": str(workspace), "files": [
        {"file": file, "queries": [query((workspace / file).read_bytes(), "use_numbers", "expand_macro")]}
    ]}, env)
    assert expansion.returncode == 0, expansion.stderr.decode()
    expanded, = json.loads(expansion.stdout)["files"][0]["results"][0]["expansions"]
    emitted, = expanded["imports"]
    star, = emitted["globs"]
    assert expanded["definition"] == "generated_imports::use_numbers"
    assert Path(expanded["definition_source"]["path"]).relative_to(workspace).as_posix() == file
    assert emitted["visibility"] is None and emitted["block_scoped"] is False
    assert emitted["span"]["start"] <= star["span"]["start"]
    assert star["span"]["end"] == star["span"]["start"] + 1 <= emitted["span"]["end"]
    print("RS003: two normal-library glob violations, identical source reused by a separate test target, "
          "test-only and nested cfg_attr origins checked under three actual Cargo modes, "
          "private macro-emitted glob retains its definition and expansion span")


def verify_aliases(binary, workspace, env):
    """Prove alias identity and extension-method participation against rustc."""
    templates = POLICY / "RS004/aliases"
    expected = json.loads((templates / "expected.json").read_bytes())
    materialize(templates, workspace)

    lock = cargo_output(workspace, env, "generate-lockfile", "--offline")
    assert lock.returncode == 0, lock.stderr.decode()
    tested = cargo_output(workspace, env, "test", "--locked", "--offline", "--lib")
    assert tested.returncode == 0 and b"1 passed" in tested.stdout, tested.stderr.decode()
    file = "src/lib.rs"
    path = workspace / file
    original = path.read_bytes()
    inputs = {"workspace": str(workspace), "files": [{"file": file, "queries": [
        *({"kind": "resolve_module_binding", "name": name} for name in expected["bindings"]),
        query(original, "value.normalized()", "resolve_method"),
    ]}]}
    checked = invoke(binary, inputs, env)
    assert checked.returncode == 0, checked.stderr.decode()
    rows = json.loads(checked.stdout)["files"][0]["results"]
    actual = {}
    for row in rows[:-1]:
        context, = row["contexts"]
        type_binding, = [binding for binding in context["bindings"] if binding["namespace"] == "type"]
        actual[row["name"]] = type_binding["definition"]
    assert actual == expected["bindings"], actual
    assert rows[-1]["owner"] == "trait" and rows[-1]["definition"] == expected["method"], rows[-1]

    for edited, code, text in [
        (original.replace(b"    extension::Normalize as _,\n", b""),
         expected["needs_underscore"], "value.normalized()"),
        (original.replace(b" as BlockingHandle", b"").replace(b"BlockingHandle", b"Handle"),
         expected["has_namespace_collision"], "Handle"),
        (original.replace(b"value.normalized()", b"value.min(10)"),
         expected["unused_underscore"], "extension::Normalize as _"),
    ]:
        assert edited != original
        path.write_bytes(edited)
        invalid = cargo_output(workspace, env, "rustc", "--locked", "--offline", "--lib",
                               "--message-format=json", "--", "-D", "unused-imports")
        require_diagnostic(invalid, code, text)

    unaliased = re.sub(rb"\bI\b", b"Item", original.replace(b" as I,", b","))
    assert unaliased != original
    path.write_bytes(unaliased)
    equivalent = cargo_output(workspace, env, "test", "--locked", "--offline", "--lib")
    assert equivalent.returncode == 0 and b"1 passed" in equivalent.stdout, equivalent.stderr.decode()
    print("RS004: exact binding owners, necessary anonymous import, real namespace conflict, "
          "unused trait import and behavior-preserving mechanical-alias removal")


def verify_fallible_methods(binary, workspace, env):
    """Tie std's panic-capable methods and same-name near cases to real behavior."""
    templates = POLICY / "RS005/method_identity"
    expected = json.loads((templates / "expected.json").read_bytes())
    materialize(templates, workspace)
    lock = cargo_output(workspace, env, "generate-lockfile", "--offline")
    assert lock.returncode == 0, lock.stderr.decode()
    tested = cargo_output(workspace, env, "test", "--locked", "--offline", "--lib")
    assert tested.returncode == 0 and b"1 passed" in tested.stdout, tested.stderr.decode()
    file = "src/lib.rs"
    source = (workspace / file).read_bytes()
    inputs = {"workspace": str(workspace), "files": [{"file": file, "queries": [
        query(source, call, "resolve_method") for call, _, _, _ in expected
    ]}]}
    resolved = invoke(binary, inputs, env)
    assert resolved.returncode == 0, resolved.stderr.decode()
    rows = json.loads(resolved.stdout)["files"][0]["results"]
    sysroot = subprocess.check_output(["rustc", "--print", "sysroot"], cwd=workspace,
                                      env=env, text=True, timeout=30).strip()
    library_core = Path(sysroot).resolve() / "lib/rustlib/src/rust/library/core"
    assert len(expected) == len(rows)
    for (_, definition, method, origin), row in zip(expected, rows):
        assert row["owner"] == "inherent" and row["definition"] == definition and row["name"] == method
        if origin == "fixture":
            assert Path(row["crate_root"]) == workspace / file, row
        else:
            assert Path(row["crate_root"]).is_relative_to(library_core), row
    print("RS005: std Result and Option failure paths, explicit default and custom same-name method "
          "matched actual Cargo behavior and definition owners")


def verify_consumers(binary, workspace, env):
    """Prove external reachability before and after removing a macro-emitted forwarding path."""
    materialize(POLICY / "AR005/external_paths", workspace)
    lock = cargo_output(workspace, env, "generate-lockfile", "--offline")
    assert lock.returncode == 0, lock.stderr.decode()
    original = cargo_output(workspace, env, "check", "--locked", "--offline", "--workspace")
    assert original.returncode == 0, original.stderr.decode()
    file = "api/src/lib.rs"
    source = (workspace / file).read_bytes()
    request = {"workspace": str(workspace), "files": [{"file": file, "queries": [
        query(source, "forward", "expand_macro"),
    ]}]}
    analysis = invoke(binary, request, env)
    assert analysis.returncode == 0, analysis.stderr.decode()
    expanded, = json.loads(analysis.stdout)["files"][0]["results"][0]["expansions"]
    forwarding, = expanded["imports"]
    assert expanded["definition"] == "forward"
    assert Path(expanded["definition_source"]["path"]) == workspace / file
    assert forwarding["visibility"] == "pub" and forwarding["block_scoped"] is False
    assert forwarding["span"]["end"] > forwarding["span"]["start"]

    cutover = source.split(b"\nmacro_rules! forward", 1)[0]
    assert cutover != source and b"pub struct Token" in cutover
    (workspace / file).write_bytes(cutover)
    canonical = cargo_output(workspace, env, "check", "--locked", "--offline", "-p", "fixture-canonical")
    assert canonical.returncode == 0, canonical.stderr.decode()
    old = cargo_output(workspace, env, "check", "--locked", "--offline", "-p", "fixture-obsolete",
                       "--message-format=json")
    require_diagnostic(old, "E0432", "api::legacy::Old")
    print("AR005: actual macro forwarding and external consumer disappear while the defining path remains usable")


def verify_public_surface(binary, workspace, env):
    """Compare each exported field and signature with its resolved storage type identities."""
    templates = POLICY / "AR002/public_surface"
    expected = json.loads((templates / "expected.json").read_bytes())
    materialize(templates, workspace)
    lock = cargo_output(workspace, env, "generate-lockfile", "--offline")
    assert lock.returncode == 0, lock.stderr.decode()
    compiled = cargo_output(workspace, env, "check", "--locked", "--offline", "--workspace")
    assert compiled.returncode == 0, compiled.stderr.decode()
    file = "models/src/lib.rs"

    def inspect(prefix):
        return invoke(binary, {"workspace": str(workspace), "files": [
            {"file": file, "queries": [{"kind": "public_surface", "module_prefix": prefix}]}
        ]}, env)

    resolved = inspect([])
    assert resolved.returncode == 0, resolved.stderr.decode()
    surface = json.loads(resolved.stdout)["files"][0]["results"][0]["surface"]
    store = workspace / "store/src/lib.rs"
    actual = []
    for member in surface["entries"]:
        exposed = sorted(
            item["definition"] for group in member["shape"].values() for item in group
            if Path(item["crate_root"]) == store
        )
        actual.append([member["definition"], member["slot"], exposed])
    assert actual == expected, actual
    hidden = inspect(["hidden"])
    assert hidden.returncode != 0 and b"No public compiled module matches" in hidden.stderr
    print("AR002: nine actual public slots checked, including five storage leaks under nested types, "
          "methods, an enum field, an alias and an opaque associated bound")


def verify_macro_dependencies(binary, workspace, env):
    """Prove the difference between hygienic ownership and actual consumer dependencies."""
    materialize(POLICY / "AR007/macro_dependencies", workspace)
    lock = cargo_output(workspace, env, "generate-lockfile", "--offline")
    assert lock.returncode == 0, lock.stderr.decode()
    success = cargo_output(workspace, env, "check", "--locked", "--offline", "-p", "fixture-consumer")
    assert success.returncode == 0, success.stderr.decode()
    consumer = "consumer/src/lib.rs"
    source = (workspace / consumer).read_bytes()
    request = {"workspace": str(workspace), "files": [{"file": consumer, "queries": [
        query(source, "::renamed::define_payload", "expand_macro"),
        query(source, "::renamed::define_token", "expand_macro"),
    ]}]}
    analyzed = invoke(binary, request, env)
    assert analyzed.returncode == 0, analyzed.stderr.decode()
    direct, hygienic = (row["expansions"][0] for row in json.loads(analyzed.stdout)["files"][0]["results"])
    assert direct["definition"] == "define_payload" and hygienic["definition"] == "define_token"
    factory = workspace / "factory/src/lib.rs"
    assert all(Path(item["definition_source"]["path"]) == factory for item in (direct, hygienic))
    roots = [root for root in direct["absolute_roots"] if root["dependency_name"] == "support"]
    assert len(roots) == 2 and all(
        Path(root["owner"]["crate_root"]) == workspace / "support/src/lib.rs" and root["owner"]["definition"] == "crate"
        for root in roots), direct["absolute_roots"]
    assert not any(row["dependency_name"] == "support" for row in hygienic["absolute_roots"])

    manifest = workspace / "consumer/Cargo.toml"
    installed = manifest.read_text()
    without_direct = installed.split('\nsupport =', 1)[0] + '\n'
    assert without_direct != installed
    manifest.write_text(without_direct)
    lock = cargo_output(workspace, env, "generate-lockfile", "--offline")
    assert lock.returncode == 0, lock.stderr.decode()
    cargo = cargo_output(workspace, env, "metadata", "--locked", "--offline", "--format-version", "1")
    assert cargo.returncode == 0
    resolved = json.loads(cargo.stdout)
    packages = {item["name"]: item["id"] for item in resolved["packages"]}
    dependencies = {item["id"]: {edge["pkg"] for edge in item["deps"]}
                    for item in resolved["resolve"]["nodes"]}
    assert packages["fixture-support"] in dependencies[packages["fixture-factory"]]
    assert packages["fixture-support"] not in dependencies[packages["fixture-consumer"]]
    missing = cargo_output(workspace, env, "check", "--locked", "--offline", "-p", "fixture-consumer",
                           "--message-format=json")
    require_diagnostic(missing, "E0433", "support")
    (workspace / consumer).write_bytes(source.replace(b"::renamed::define_payload!();\n", b""))
    accepted = cargo_output(workspace, env, "check", "--locked", "--offline", "-p", "fixture-consumer")
    assert accepted.returncode == 0, accepted.stderr.decode()
    print("AR007: the resolved macro dependency requires a direct Cargo edge; $crate keeps its "
          "defining identity through rename and name shadowing")


def verify_factory_ownership(binary, workspace, env):
    """Check factory semantics against independent Rust execution and nominal ownership."""
    templates = POLICY / "FD002/factory_owner"
    expected = json.loads((templates / "expected.json").read_bytes())
    materialize(templates, workspace)
    for arguments in (
        ("generate-lockfile", "--offline"),
        ("clippy", "--locked", "--offline", "--all-targets", "--", "-D", "warnings"),
        ("test", "--locked", "--offline", "--", "--exact", "tests::semantic_differences_are_observable"),
    ):
        build = cargo_output(workspace, env, *arguments)
        assert build.returncode == 0, build.stderr.decode()
    assert b"test tests::semantic_differences_are_observable ... ok" in build.stdout

    file = "src/lib.rs"
    source = (workspace / file).read_bytes()
    queries = [
        function_query(source, case["function"], case["owner"] == "inherent")
        for case in expected
    ]
    authored = source.split(b"#[cfg(test)]", 1)[0]
    queries.extend(query(authored, value, "resolve_call") for value in ("Mode::Retry(3)", "Budget(2)"))
    request = {"workspace": str(workspace), "files": [{"file": file, "queries": queries}]}
    analysis = invoke(binary, request, env)
    assert analysis.returncode == 0, analysis.stderr.decode()
    rows = json.loads(analysis.stdout)["files"][0]["results"]
    assert len(rows) == len(expected) + 2
    core = Path(subprocess.check_output(
        ["rustc", "--print", "sysroot"], cwd=workspace, env=env, text=True,
    ).strip()) / "lib/rustlib/src/rust/library/core/src/lib.rs"
    crate_roots = {
        "factory-owner": workspace / file,
        "foreign-owner": workspace / "foreign/src/lib.rs",
        "core": core.resolve(),
    }
    for row, case in zip(rows[:-2], expected, strict=True):
        assert row["definition"].rsplit("::", 1)[-1] == case["function"]
        factory = row["factory"]
        assert row["association"] == case["owner"] and factory["construction"] == case["body"], row
        if case["return"] is None:
            assert factory["returns"] is None, row
        else:
            owner = factory["returns"]
            assert owner["definition"] == case["return"], row
            assert Path(owner["crate_root"]) == crate_roots[case["crate"]], row
    assert rows[-2]["callee"]["kind"] == "tuple_enum_variant", rows[-2]
    assert rows[-1]["callee"]["kind"] == "tuple_constructor", rows[-1]
    print(f"FD002: {len(expected)} compiled factories checked against nominal owner, body and actual behavior")


def verify_persistence_ports(binary, workspace, env):
    """Compare declared storage bounds with actual independent Cargo consumers."""
    templates = POLICY / "FD007/persistence_ports"
    expected = json.loads((templates / "expected.json").read_bytes())
    materialize(templates, workspace)
    for arguments in (
        ("generate-lockfile", "--offline"),
        ("clippy", "--locked", "--offline", "--workspace", "--all-targets", "--", "-D", "warnings"),
        ("test", "--locked", "--offline", "-p", "fixture-consumer", "--test", "surface"),
    ):
        build = cargo_output(workspace, env, *arguments)
        assert build.returncode == 0, build.stderr.decode()
    assert b"test external_caller_sees_boundaries ... ok" in build.stdout

    file = "repository/src/lib.rs"
    report = invoke(binary, {"workspace": str(workspace), "files": [
        {"file": file, "queries": [{"kind": "public_surface"}]},
    ]}, env)
    assert report.returncode == 0, report.stderr.decode()
    surface = json.loads(report.stdout)["files"][0]["results"][0]["surface"]
    assert "declared_function_type_bounds" in surface["covered_members"]
    entries = surface["entries"]
    assert all(entry["definition"] not in expected["private_or_inactive"] for entry in entries)
    store = workspace / "store/src/lib.rs"
    repository = workspace / file
    facts = {}
    for entry in entries:
        for owners in entry["shape"].values():
            for owner in owners:
                facts.setdefault(Path(owner["crate_root"]), set()).add(
                    (entry["definition"], entry["slot"], owner["definition"])
                )
    assert facts[store] == {tuple(row) for row in expected["external_storage_types"]}, facts[store]
    assert tuple(expected["local_controlled_bound"]) in facts[repository]

    consumer = workspace / "consumer/tests/surface.rs"
    original = consumer.read_text()
    consumer.write_text(original.replace(
        "assert_eq!(public_node(&GatewayNode(3)), 3);",
        "assert_eq!(from_parameter(&GatewayNode(3)), 3);",
    ))
    external_bound = cargo_output(workspace, env, "check", "--locked", "--offline",
                                  "-p", "fixture-consumer", "--test", "surface", "--message-format=json")
    require_diagnostic(external_bound, "E0277", "from_parameter(&GatewayNode(3))")
    print("FD007: direct, named, where-clause and opaque database bounds resolved in actual Cargo consumers")


def verify_unary_owners(binary, workspace, env):
    """Separate a direct local field from overloaded access and other effects."""
    templates = POLICY / "FD003/unary_owner"
    expected = json.loads((templates / "expected.json").read_bytes())
    materialize(templates, workspace)
    for arguments in (
        ("generate-lockfile", "--offline"),
        ("clippy", "--locked", "--offline", "--all-targets", "--", "-D", "warnings"),
        ("test", "--locked", "--offline", "--", "--exact", "tests::owner_and_effects_are_observable"),
    ):
        build = cargo_output(workspace, env, *arguments)
        assert build.returncode == 0, build.stderr.decode()
    assert b"test tests::owner_and_effects_are_observable ... ok" in build.stdout

    file = "src/lib.rs"
    source = (workspace / file).read_bytes()
    queries = [
        function_query(source, case["function"], case["association"] == "inherent")
        for case in expected
    ]
    report = invoke(binary, {"workspace": str(workspace), "files": [
        {"file": file, "queries": queries},
    ]}, env)
    assert report.returncode == 0, report.stderr.decode()
    rows = json.loads(report.stdout)["files"][0]["results"]
    roots = {"unary-owner": workspace / file, "foreign-owner": workspace / "foreign/src/lib.rs"}
    for row, case in zip(rows, expected, strict=True):
        assert row["definition"].rsplit("::", 1)[-1] == case["function"], row
        fact = row["unary"]
        assert row["association"] == case["association"] and fact["usage"] == case["usage"], row
        assert fact["operand"]["definition"] == case["operand"], row
        assert Path(fact["operand"]["crate_root"]) == roots[case["crate"]], row
    print(f"FD003: {len(expected)} unary cases matched typed operands, bindings and actual effects")


def verify_multiple_inputs(binary, workspace, env):
    """Bind writes and constructed results to the actual inputs of a Rust function."""
    templates = POLICY / "FD004/multi_owner"
    expected = json.loads((templates / "expected.json").read_bytes())
    materialize(templates, workspace)
    for arguments in (
        ("generate-lockfile", "--offline"),
        ("clippy", "--locked", "--offline", "--all-targets", "--", "-D", "warnings"),
        ("test", "--locked", "--offline", "--lib", "--", "--exact", "tests::only_actual_owner_changes"),
    ):
        build = cargo_output(workspace, env, *arguments)
        assert build.returncode == 0, build.stderr.decode()
    assert b"test tests::only_actual_owner_changes ... ok" in build.stdout

    file = "src/lib.rs"
    source = (workspace / file).read_bytes()
    queries = [
        function_query(source, case["function"], case["association"] == "inherent")
        for case in expected
    ]
    report = invoke(binary, {"workspace": str(workspace), "files": [
        {"file": file, "queries": queries},
    ]}, env)
    assert report.returncode == 0, report.stderr.decode()
    rows = json.loads(report.stdout)["files"][0]["results"]
    for row, case in zip(rows, expected, strict=True):
        assert row["definition"].rsplit("::", 1)[-1] == case["function"], row
        fact = row["multiple_inputs"]
        assert row["association"] == case["association"] and fact["parameter_count"] >= 2, row
        assert [[mutation["index"], mutation["operand"]["definition"],
                 len(mutation["assignments"]), len(mutation["exclusive_calls"]),
                 len(mutation["exclusive_arguments"])]
                for mutation in fact["mutations"]] == case["mutation"], row
        for mutation in fact["mutations"]:
            assert Path(mutation["operand"]["crate_root"]) == workspace / file, row
            for name, token in (("assignments", b"committed = next"), ("exclusive_calls", b".commit("),
                                ("exclusive_arguments", b"journal")):
                for span in mutation[name]:
                    assert token in source[span["start"]:span["end"]], row
        if case["constructed"] is None:
            assert fact["constructed"] is None, row
        else:
            assert fact["constructed"] == {
                "definition": case["constructed"], "crate_root": str(workspace / file),
            }, row
        if case["function"] == "read_state":
            callee = row["body"]["callee"]
            assert callee["definition"] == "bool::then_some", row
            assert callee["crate_root"].endswith("/core/src/lib.rs"), row
    print(f"FD004: {len(expected)} multi-input cases matched actual binding, writes and construction")


def verify_conversion_traits(binary, workspace, env):
    """Exercise standard conversions, required trait members and real result coercions."""
    templates = POLICY / "FD006/conversion_traits"
    expected = json.loads((templates / "expected.json").read_bytes())
    materialize(templates, workspace)
    for arguments in (
        ("generate-lockfile", "--offline"),
        ("clippy", "--locked", "--offline", "--all-targets", "--", "-D", "warnings"),
        ("test", "--locked", "--offline", "--lib", "--", "--exact", "tests::observable_conversion_contracts"),
    ):
        build = cargo_output(workspace, env, *arguments)
        assert build.returncode == 0, build.stderr.decode()
    assert b"test tests::observable_conversion_contracts ... ok" in build.stdout

    file = "src/lib.rs"
    source = (workspace / file).read_bytes()
    queries = [
        function_query(source, case["function"], case["association"] == "trait",
                       "" if case["association"] == "trait" else "pub ")
        for case in expected
    ]
    report = invoke(binary, {"workspace": str(workspace), "files": [
        {"file": file, "queries": queries},
    ]}, env)
    assert report.returncode == 0, report.stderr.decode()
    rows = json.loads(report.stdout)["files"][0]["results"]
    sysroot = Path(subprocess.check_output(
        ["rustc", "--print", "sysroot"], cwd=workspace, env=env, text=True,
    ).strip()).resolve()
    core = sysroot / "lib/rustlib/src/rust/library/core/src/lib.rs"
    for row, case in zip(rows, expected, strict=True):
        assert row["definition"].rsplit("::", 1)[-1] == case["function"], row
        assert row["association"] == case["association"], row
        assert row["required_trait_member"] == case.get("required_trait_member", False), row
        body = row["body"]
        assert body["kind"] == "single_tail_call", row
        assert body["positional_parameters"] == case["positional"], row
        assert body["return_adjusted"] == case["adjusted_return"], row
        callee = body["callee"]
        assert callee["definition"] == case["callee"], row
        assert Path(callee["crate_root"]) == (core if case["builtin"] else workspace / file), row
    print(f"FD006: {len(expected)} conversions matched standard identities, actual obligations and coercion")


def verify_error_conversions(binary, workspace, env):
    """Prove that unit conversion erases real errors through the Rust operator."""
    templates = POLICY / "CT005/error_causes"
    expected = json.loads((templates / "expected.json").read_bytes())
    materialize(templates, workspace)
    for arguments in (
        ("generate-lockfile", "--offline"),
        ("clippy", "--locked", "--offline", "--all-targets", "--", "-D", "warnings"),
        ("test", "--locked", "--offline", "--lib", "--", "--exact", "tests::actual_cause_retention"),
    ):
        build = cargo_output(workspace, env, *arguments)
        assert build.returncode == 0, build.stderr.decode()
    assert b"test tests::actual_cause_retention ... ok" in build.stdout
    file = "src/lib.rs"
    source = (workspace / file).read_bytes()

    def trait_query(header):
        start = source.index(header.encode())
        end = source.index(b"\n}", start) + 2
        return {"kind": "inspect_error_conversion", "span": {"start": start, "end": end}}

    request = {"workspace": str(workspace), "files": [
        {"file": file, "queries": [trait_query(case["implementation"]) for case in expected]},
    ]}
    report = invoke(binary, request, env)
    assert report.returncode == 0, report.stderr.decode()
    rows = json.loads(report.stdout)["files"][0]["results"]
    for row, case in zip(rows, expected, strict=True):
        assert row["implementation_crate_root"] == str(workspace / file), row
        assert row["source_type"].split("<", 1)[0] == case["source"], row
        assert row["source_is_error"] == case["error"], row
        assert row["source_owns_boxed_error"] == case.get("boxed_error", False), row
        assert row["destination_is_unit"] == case["unit"], row
        assert row["display_only"] == case.get("display_only", False), row
        assert row["conversion_trait"]["definition"] == "convert::From", row
        assert row["conversion_trait"]["crate_root"].endswith("/core/src/lib.rs"), row
    invalid = {**request, "files": [{"file": file, "queries": [trait_query("impl Error for JournalFault")]}]}
    refusal = invoke(binary, invalid, env)
    assert refusal.returncode != 0 and b"Expected the selected standard-library From trait" in refusal.stderr
    print(f"CT005: {len(expected)} real From implementations matched actual Error bounds and cause behavior")


def verify_serde_flows(binary, workspace, env):
    """Check payload identity, independent bindings and real Serde field behavior."""
    templates = POLICY / "CT004/serde_flow"
    expected = json.loads((templates / "expected.json").read_bytes())
    materialize(templates, workspace)
    for arguments in (
        ("generate-lockfile", "--offline"),
        ("clippy", "--locked", "--offline", "--all-targets", "--", "-D", "warnings"),
        ("test", "--locked", "--offline", "--lib", "--", "--exact", "tests::flows_have_distinct_results"),
    ):
        build = cargo_output(workspace, env, *arguments)
        assert build.returncode == 0, build.stderr.decode()
    assert b"test tests::flows_have_distinct_results ... ok" in build.stdout
    metadata = cargo_output(workspace, env, "metadata", "--locked", "--offline", "--format-version", "1")
    assert metadata.returncode == 0, metadata.stderr.decode()
    packages = json.loads(metadata.stdout)["packages"]
    serde_json, = (item for item in packages if (item["name"], item["version"]) == ("serde_json", "1.0.154"))
    crate_root, = (Path(target["src_path"]) for target in serde_json["targets"] if target["kind"] == ["lib"])
    serde_derive, = (item for item in packages if (item["name"], item["version"]) == ("serde_derive", "1.0.229"))
    derive_root, = (target["src_path"] for target in serde_derive["targets"] if target["kind"] == ["proc-macro"])

    file = "src/lib.rs"
    source = (workspace / file).read_bytes()
    queries = []
    for case in expected:
        request = function_query(source, case["function"], False)
        request["kind"] = "inspect_serde_flow"
        queries.append(request)
    analysis = invoke(binary, {"workspace": str(workspace), "files": [
        {"file": file, "queries": queries},
    ]}, env)
    assert analysis.returncode == 0, analysis.stderr.decode()
    rows = json.loads(analysis.stdout)["files"][0]["results"]
    for row, case in zip(rows, expected, strict=True):
        assert row["definition"] == case["function"] and row["crate_root"] == str(workspace / file)
        if case["flow"] is None:
            assert not row["flows"], row
            continue
        flow, = row["flows"]
        assert [flow["representation"], flow["data_flow"]] == case["flow"], row
        assert flow["source_type"] == case["source"] and flow["output_type"] == case["output"], row
        assert flow["same_type"] == (case["source"] == case["output"]), row
        assert flow["other_uses"] == case.get("other_uses", 0), row
        assert flow["opaque_macros"] == case.get("opaque_macros", False), row
        for record, fields in zip(("source_record", "output_record"),
                                  case.get("scalar_fields", [{}, {}]), strict=True):
            assert flow[record]["scalar_fields"] == fields, row
            assert flow[record]["type_has_serde_attributes"] == case.get("type_has_serde_attributes", False), row
            assert {entry["definition"] for entry in flow[record]["derives"]} == {"Serialize", "Deserialize"}, row
            assert all(entry["crate_root"] == derive_root for entry in flow[record]["derives"]), row
        helpers = case.get("helpers", [[], []])
        for direction, definitions in zip(("encoder", "decoder"), helpers, strict=True):
            assert Path(flow[direction]["crate_root"]) == crate_root, row
            assert flow[f"{direction}_helpers"] == [
                {"definition": name, "crate_root": str(workspace / file)} for name in definitions
            ], row
            span = flow[f"{direction}_span"]
            assert source[span["start"]:span["end"]].startswith(b"codec::" if definitions else b"wire::"), row
    print(f"CT004: {len(expected)} Serde flows matched actual Cargo roots, input identity and behavior")


def verify_native_macro_arguments(binary, workspace, env):
    """Check exact expression origins in actual default, feature and test contexts."""
    materialize(POLICY / "RS007/macro_arguments", workspace)
    file = "src/lib.rs"
    source = (workspace / file).read_bytes()
    placements = {
        "eq": "::core::assert_eq",
        "nested": "::core::assert",
        "format": "::std::format",
        "literal": "::std::format",
        "shadow": "assert",
        "generated": "read_local",
        "feature": "::core::assert",
        "test": "::core::assert_eq",
    }

    def case(label):
        start = source.index(("rs007:" + label + "\n").encode())
        line_start = source.index(b"\n", start) + 1
        line_end = source.index(b"\n", line_start)
        text = placements[label].encode()
        callee = source.index(text + b"!", line_start, line_end)
        record = {"kind": "expand_macro", "native_blocks": True,
                  "span": {"start": callee, "end": callee + len(text)}}
        unsafe_start = source.find(b"unsafe {", callee, line_end)
        return record, unsafe_start

    def compiled_rows(output):
        assert output.returncode == 0, output.stderr.decode()
        report = json.loads(output.stdout)
        file_row, = report["files"]
        assert file_row["file"] == file
        return file_row["results"]

    def origin_offsets(row):
        observations = []
        for expansion in row["expansions"]:
            for site in expansion["native_unsafe_blocks"]:
                origin = site["exact_token_origin"]
                if site["lowered"] and origin and Path(origin["path"]) == workspace / file:
                    lo, hi = origin["span"]["start"], origin["span"]["end"]
                    assert source[lo:hi] == b"unsafe"
                    observations.append(lo)
        return set(observations)

    for name, test_cfg, features in (
        ("default", False, []), ("harness", True, []), ("alternate", True, ["alternate"]),
    ):
        cargo_args = ["test" if test_cfg else "check", "--locked", "--offline", "--lib"]
        if features:
            cargo_args += ["--features", ",".join(features)]
        actual = cargo_output(workspace, env, *cargo_args)
        assert actual.returncode == 0, (name, actual.stderr.decode())
        active = ["eq", "nested", "format", "literal", "shadow", "generated"]
        if test_cfg:
            active.append("test")
        if features:
            active.append("feature")
        request = {"workspace": str(workspace), "test_cfg": test_cfg, "features": features}
        rows = compiled_rows(invoke(binary, {**request, "files": [
            {"file": file, "queries": [case(label)[0] for label in active]},
        ]}, env))
        for label, row in zip(active, rows, strict=True):
            original = origin_offsets(row)
            root = row["expansions"][0]
            if label in ("literal", "shadow"):
                lo = case(label)[0]["span"]["start"]
                hi = source.index(b"\n", lo)
                assert not any(lo <= offset < hi for offset in original), (label, row)
            if label == "shadow":
                assert not any(site["lowered"] for branch in row["expansions"]
                               for site in branch["native_unsafe_blocks"]), row
            if label == "shadow":
                assert root["definition_source"] is not None
                assert Path(root["definition_source"]["path"]) == workspace / file
            elif label == "generated":
                assert any(site["lowered"] for branch in row["expansions"]
                           for site in branch["native_unsafe_blocks"]), row
                assert case(label)[1] < 0
            elif label not in ("literal",):
                assert case(label)[1] in original, (label, row)
                assert Path(root["crate_root"]) != workspace / file, row

        for label in ("test", "feature"):
            if label in active:
                continue
            inactive = invoke(binary, {**request, "files": [
                {"file": file, "queries": [case(label)[0]]},
            ]}, env)
            if inactive.returncode == 0:
                assert not origin_offsets(compiled_rows(inactive)[0]), (name, label)
            else:
                assert (b"Expand " in inactive.stderr
                        or b"Expected a macro invocation" in inactive.stderr), inactive.stderr
    verify_attributed_native_macro(binary, workspace, env)
    print("RS007: actual macro argument, string, lexical shadow, generated output and cfg contexts")


def verify_attributed_native_macro(binary, workspace, env):
    """Require exact callee and unsafe provenance through a real test attribute."""
    selector = "attributed_tests::forwarded_macro_preserves_source"
    actual = cargo_output(workspace, env, "test", "--locked", "--offline", "--lib",
                          selector, "--", "--exact")
    assert actual.returncode == 0, actual.stderr.decode()
    assert f"test {selector} ... ok".encode() in actual.stdout and b"1 passed" in actual.stdout

    package_graph = cargo_output(workspace, env, "metadata", "--locked", "--offline", "--format-version=1")
    assert package_graph.returncode == 0, package_graph.stderr.decode()
    tokio_macros, = (package for package in json.loads(package_graph.stdout)["packages"]
                     if package["name"] == "tokio-macros")
    macro_root, = (target["src_path"] for target in tokio_macros["targets"]
                   if target["kind"] == ["proc-macro"])

    file = "src/attributed.rs"
    source = (workspace / file).read_bytes()
    start = source.index(b"#[tokio::test]")
    end = source.index(b"\n}", start) + len(b"\n}")
    attribute_span = {"start": start, "end": end}
    compiled = {"workspace": str(workspace), "test_cfg": True, "all_targets": True, "files": [
        {"file": file, "queries": [
            {"kind": "module_contexts"},
            {"kind": "expand_attribute", "span": attribute_span, "native_blocks": True},
            {**query(source, "::core::assert_eq", "expand_macro"), "native_blocks": True},
            {**query(source, "omit_native_input", "expand_macro"), "native_blocks": True},
        ]},
    ]}
    output = invoke(binary, compiled, env)
    assert output.returncode == 0, output.stderr.decode()
    report = json.loads(output.stdout)
    assert report["test_cfg"] is True and report["all_targets"] is True
    assert not report["features"] and report["no_default_features"] is False
    file_report, = report["files"]
    contexts, outer, forwarded, discarded = file_report["results"]
    context, = contexts["contexts"]
    assert Path(context["crate_root"]) == workspace / "src/lib.rs"
    assert context["segments"] == ["attributed_tests"] and "test" in context["cfg_flags"]
    assert outer["span"] == attribute_span and outer["expansions"][0]["crate_root"] == macro_root
    assert all("native_unsafe_blocks" in branch for branch in outer["expansions"])
    assert forwarded["attribute_item"] == attribute_span
    assert discarded["attribute_item"] == attribute_span
    assert Path(discarded["expansions"][0]["crate_root"]) == workspace / "src/lib.rs"
    assert Path(forwarded["expansions"][0]["crate_root"]) != workspace / "src/lib.rs"
    blocks = [block for branch in forwarded["expansions"] for block in branch["native_unsafe_blocks"]
              if block["lowered"] and block["exact_token_origin"]]
    keyword = source.index(b"unsafe")
    assert any(block["exact_token_origin"] == {
        "path": str(workspace / file), "span": {"start": keyword, "end": keyword + len(b"unsafe")},
    } for block in blocks), forwarded
    assert not any(block["lowered"] for branch in discarded["expansions"]
                   for block in branch["native_unsafe_blocks"]), discarded

    inactive = invoke(binary, {**compiled, "test_cfg": False}, env)
    assert inactive.returncode != 0
    assert (b"no module in the selected Cargo graph" in inactive.stderr
            or b"absent from the Cargo graph" in inactive.stderr), inactive.stderr
    print("RS007: Cargo libtest and exact native source tokens through a Tokio attribute")


def compile_policy_fixture(name, workspace, env):
    """Compile the independent rule inputs before accepting a diagnostic."""
    materialize(POLICY / name, workspace)
    if not (workspace / "Cargo.lock").is_file():
        outcome = cargo_output(workspace, env, "generate-lockfile", "--offline")
        assert outcome.returncode == 0, outcome.stderr.decode()
    outcome = cargo_output(workspace, env, "check", "--locked", "--offline", "--workspace", "--all-targets")
    assert outcome.returncode == 0, outcome.stderr.decode()


def verify_runtime_fields(binary, workspace, env):
    """Distinguish actual runtime types behind equivalent container syntax."""
    compile_policy_fixture("AR004/runtime_fields", workspace, env)
    path = "wire/src/lib.rs"
    request = {"workspace": str(workspace), "files": [{
        "file": path, "queries": [{"kind": "public_surface", "module_prefix": []}],
    }]}
    outcome = invoke(binary, request, env)
    assert outcome.returncode == 0, outcome.stderr.decode()
    entries = json.loads(outcome.stdout)["files"][0]["results"][0]["surface"]["entries"]
    actual = {}
    for entry in entries:
        if entry["definition"] in {"Local", "Foreign"} and entry["slot"] == "field:handle":
            assert entry["definition"] not in actual
            actual[entry["definition"]] = {Path(row["crate_root"]) for row in entry["shape"]["nominal_types"]
                                           if row["definition"] == "Handle"}
    assert actual == {"Local": {workspace / path}, "Foreign": {workspace / "runtime/src/lib.rs"}}, actual
    print("AR004: same-named nested fields resolve to the actual local or runtime Cargo library")


def verify_rust_use_sites(binary, workspace, env):
    """Exercise the default and test targets, including source tokens passed into macros."""
    compile_policy_fixture("RS004/use_sites", workspace, env)
    for arguments, case in (
        (("--lib",), "positive::tests::exported_macro_retains_its_defining_crate"),
        (("--lib",), "positive::tests::projections_keep_their_owning_trait_and_impl_bindings"),
        (("--lib",), "positive::tests::attributed_projections_use_compiled_generic_bindings"),
        (("--lib",), "positive::generated_tests::separate_module_is_allowed"),
        (("--lib",), "negative::tests::conditional_source_still_compiles"),
        (("--lib",), "negative::tests::attributed_and_derived_bodies_switch_in_the_test_target"),
        (("--lib",), "negative::tests::a_nested_macro_keeps_the_original_type_binding"),
        (("--lib",), "positive::tests::nested_record_uses_alias"),
        (("--lib",), "negative::tests::nested_record_uses_enum"),
        (("--lib",), "positive::tests::attributed_macro_uses_short_variant"),
        (("--lib",), "negative::tests::attributed_macro_uses_qualified_variant"),
        (("--test", "default_library"), "an_external_test_uses_the_default_library_body_and_exported_macro"),
    ):
        result = cargo_output(workspace, env, "test", "--locked", "--offline", "-p", "path_consumer",
                              *arguments, case, "--", "--exact")
        assert result.returncode == 0, result.stderr.decode()
        assert f"test {case} ... ok".encode() in result.stdout.splitlines(), result.stdout
        assert b"test result: ok. 1 passed; 0 failed; 0 ignored;" in result.stdout

    owner, consumer = ("owner/src/lib.rs", "consumer/src/lib.rs")
    positive = "consumer/src/positive.rs"
    negative = "consumer/src/negative.rs"
    for harness in (False, True):
        files = [{"file": file, "queries": [{"kind": "crate_rust_use_sites"}]} for file in (owner, consumer)]
        files.append({"file": positive, "queries": [{"kind": "resolve_module_binding", "name": name}
                                                   for name in ("Builder", "TokioRuntimeBuilder")]})
        outcome = invoke(binary, {"workspace": str(workspace), "all_targets": harness,
                                   "test_cfg": harness, "files": files}, env)
        assert outcome.returncode == 0, outcome.stderr.decode()
        report = json.loads(outcome.stdout)
        assert report["test_cfg"] is harness and report["all_targets"] is harness
        resolved = {}
        advice = {}
        definitions = {}
        for entry in report["files"][:2]:
            found, = entry["results"]
            assert found["kind"] == "crate_rust_use_sites"
            krate, = found["crates"]
            assert Path(krate["crate_root"]) == workspace / entry["file"]
            assert ("test" in krate["cfg_flags"]) is harness
            for module in krate["modules"]:
                name = Path(module["file"]).relative_to(workspace).as_posix()
                assert name not in resolved, name
                source = (workspace / name).read_bytes()
                resolved[name] = [
                    (row["rule"], source[row["span"]["start"]:row["span"]["end"]].decode(),
                     row.get("expected_name"))
                    for row in module["findings"]
                ]
                advice[name] = {row["import"]["path"] for row in module["findings"] if "import" in row}
                definitions[name] = {source[row["span"]["start"]:row["span"]["end"]].decode(): row["definition"]
                                     for row in module["findings"] if "definition" in row}
        assert set(resolved) == {owner, consumer, positive, negative}, resolved
        assert not any(resolved[name] for name in (owner, consumer, positive)), resolved
        rejected = resolved[negative]
        for reason, source in (
            ("qualified_type", "Projection::Item"),
            ("qualified_type", "path_owner::backend::Builder"),
            ("qualified_type", "anyhow::Result<path_owner::backend::Builder>"),
            ("qualified_call_or_value", "path_owner::backend::Builder::begin"),
            ("qualified_call_or_value", "path_owner::backend::Packet::Receipt"),
            ("qualified_call_or_value", "tokio::time::sleep"),
            ("expanded_test_configuration", "selects_test!()"),
        ):
            assert (reason, source, None) in rejected, rejected
        assert rejected.count(("qualified_type", "Projection::Item", None)) == 3, rejected
        assert rejected.count(("qualified_type", "path_owner::backend::Builder", None)) == 4, rejected
        assert ("expanded_test_configuration", "#[test_body]\npub struct Attribute;", None) in rejected, rejected
        assert ("expanded_test_configuration", "#[derive(TestBody)]", None) in rejected, rejected
        for bad, expected in (("Result as IoResult", "StdResult"), ("ErrorKind as StdIoErrorKind", "StdErrorKind"),
                              ("anyhow::Result as ContextResult", "AnyhowResult"), ("IoResult<()>", "StdResult"),
                              ("StdIoErrorKind", "StdErrorKind"),
                              ("ContextResult<Option<StdIoErrorKind>>", "AnyhowResult")):
            assert ("standard_error_alias", bad, expected) in rejected, rejected
        assert "tokio::time" in advice[negative], advice[negative]
        variant = definitions[negative]["path_owner::backend::Packet::Receipt"]
        assert variant == {"crate_root": str(workspace / owner), "definition": "backend::Packet::Receipt"}, variant
        assert (("qualified_call_or_value", "std::io::ErrorKind::Other", None) in rejected) is harness
        assert (("qualified_call_or_value", "std::io::ErrorKind::TimedOut", None) in rejected) is harness
        builders = {}
        for found in report["files"][2]["results"]:
            context, = found["contexts"]
            identity, = (binding for binding in context["bindings"] if binding["namespace"] == "type")
            builders[found["name"]] = (Path(identity["crate_root"]), identity["definition"])
        assert builders["Builder"] == (workspace / owner, "backend::Builder")
        path, definition = builders["TokioRuntimeBuilder"]
        assert "tokio-1.53.3" in path.parts and definition.endswith("::Builder"), builders
    print("RS001/RS004 and function test-mode branching: Cargo default and harness, two Builder identities, "
          "three error aliases, attributed generic projections and twelve executed behaviors across macro forms")


def verify_aliases_and_use_sites(binary, workspace, env):
    verify_aliases(binary, workspace / "bindings", env)
    verify_rust_use_sites(binary, workspace / "use-sites", env)


def verify_sdk_use_sites(binary, output, compiler):
    """Compile the actual distribution consumers against the current staged SDK."""
    from build_receipt import BuildReceipt
    from check import digest, require
    from release.sdk_staging import FIXTURES, check_archived_sources, lock_consumer, registry, stage_consumer

    output.mkdir()
    release = BuildReceipt.load(output, copy_events=False)
    require(release is not None, "Consumer use-site checking needs the current shared Release")
    target = Path(release.manifest["target"])
    packages = target / "package"
    expected = check_archived_sources(packages, release.manifest["inputs_sha256"])
    env = {key: value for key, value in os.environ.items()
           if not key.startswith(("NG_", "CARGO_", "RUSTUP_", "RUSTFLAGS"))}
    env.update(RUSTUP_TOOLCHAIN=compiler, CARGO_BUILD_JOBS="2", CARGO_TARGET_DIR=str(target / "sdk-use-sites-cargo"))
    # All three workspaces resolve the same original SDK source and the four staged archives.
    cargo_home = output / "cargo-home"
    cargo_home.mkdir()
    env["CARGO_HOME"] = str(cargo_home)
    cases, violations = {}, []
    with registry(packages) as (index, sums):
        require(sums == expected, "Staged SDK use-site inputs changed")
        for role in ("budget", "northward", "southward"):
            work = output / role
            inputs = stage_consumer(role, work, index)
            lock = lock_consumer(role, work, index, sums, env)
            command = ["cargo", "check", "--locked", "--all-targets"]
            with (work / "check.stdout").open("xb") as out, (work / "check.stderr").open("xb") as err:
                checked = subprocess.run(command, cwd=work, env=env, stdout=out, stderr=err, check=False, timeout=420)
            require(checked.returncode == 0, f"Staged SDK {role} Cargo check failed, see {err.name}")
            file = "src/lib.rs"
            reports = {}
            for mode, test in (("default", False), ("test", True)):
                request = {"workspace": str(work), "all_targets": test, "test_cfg": test,
                           "files": [{"file": file, "queries": [{"kind": "crate_rust_use_sites"}]}]}
                (work / f"{mode}-request.json").write_text(json.dumps(request) + "\n")
                raw = invoke(binary, request, env)
                log = work / f"{mode}.json"
                log.write_bytes(raw.stdout)
                (work / f"{mode}.stderr").write_bytes(raw.stderr)
                require(raw.returncode == 0, f"Staged SDK {role} {mode} did not resolve: {raw.stderr.decode(errors='replace')}")
                report = json.loads(raw.stdout)
                item, = report["files"]
                result, = item["results"]
                krate, = result["crates"]
                require(item["file"] == file and report["test_cfg"] is test and report["all_targets"] is test
                        and Path(krate["crate_root"]) == work / file and ("test" in krate["cfg_flags"]) is test,
                        f"Wrong Cargo {mode} root for the staged SDK {role}")
                count = sum(module["inspected_paths"] for module in krate["modules"])
                require(count > 0, f"No inspected Rust paths in the staged SDK {role} {mode}")
                for module in krate["modules"]:
                    relative = Path(module["file"]).relative_to(work)
                    violations.extend((FIXTURES / role / relative, mode, finding) for finding in module["findings"])
                reports[mode] = {"inspected_paths": count, "report_sha256": digest(log)}
            require(all(digest(work / name) == inputs[name] for name in inputs if name.endswith(".rs")),
                    f"Staged SDK {role} source changed during use-site inspection")
            cases[role] = {"inputs_sha256": inputs, "cargo_lock_sha256": digest(lock), "cargo_check_exit": checked.returncode,
                           "cargo_check_stdout_sha256": digest(work / "check.stdout"),
                           "cargo_check_stderr_sha256": digest(work / "check.stderr"), "modes": reports}
    require(check_archived_sources(packages, release.manifest["inputs_sha256"]) == expected,
            "Staged SDK archives changed during use-site inspection")
    for file, mode, finding in violations:
        line = file.read_bytes().count(b"\n", 0, finding["span"]["start"]) + 1
        print(f"{file.relative_to(ROOT)}:{line}: {mode}: {finding}", file=sys.stderr)
    require(not violations, f"{len(violations)} staged SDK consumer use-site diagnostics")
    with (output / "terminal.json").open("x") as stream:
        json.dump({"schema_version": 1, "release_sha256": digest(release.path), "archives_sha256": expected,
                   "exit_code": 0, "consumers": cases}, stream, indent=2)
        stream.write("\n")
    print(f"RS004: {len(cases)} actual staged SDK consumers checked under default and test Cargo modes")


def verify_ambient_calls(binary, workspace, env):
    """Distinguish the actual ambient accessor from an independently owned operation."""
    compile_policy_fixture("AR006/ambient_calls", workspace, env)
    path = "client/src/lib.rs"
    source = (workspace / path).read_bytes()
    sites = [query(source, name, "resolve_call") for name in
             ("renamed::get_db_connection()", "isolated::get_db_connection()")]
    request = {"workspace": str(workspace), "files": [{"file": path, "queries": sites}]}
    outcome = invoke(binary, request, env)
    assert outcome.returncode == 0, outcome.stderr.decode()
    entries = json.loads(outcome.stdout)["files"][0]["results"]
    actual = [(Path(row["callee"]["crate_root"]), row["callee"]["definition"]) for row in entries]
    assert actual == [(workspace / "repository/src/lib.rs", "get_db_connection"),
                      (workspace / path, "isolated::get_db_connection")], actual
    print("AR006: aliased access and a same-named local operation resolve to distinct compiled owners")


def verify_policy_fixtures(binary, workspace, env):
    """Run the independent Cargo projects that qualify each implemented rule."""
    qualified = []
    for name, verify in (
        ("rs003", verify_import_origins),
        ("rs004", verify_aliases_and_use_sites),
        ("rs005", verify_fallible_methods),
        ("ar005", verify_consumers),
        ("ar002", verify_public_surface),
        ("ar004", verify_runtime_fields),
        ("ar006", verify_ambient_calls),
        ("ar007", verify_macro_dependencies),
        ("rs007", verify_native_macro_arguments),
        ("fd002", verify_factory_ownership),
        ("fd007", verify_persistence_ports),
        ("fd003", verify_unary_owners),
        ("fd004", verify_multiple_inputs),
        ("fd006", verify_conversion_traits),
        ("ct004", verify_serde_flows),
        ("ct005", verify_error_conversions),
    ):
        verify(binary, workspace / name, env)
        qualified.append(name.upper())
    return qualified


def write_rules(path, rules):
    if path is not None:
        with path.open("x") as output:
            json.dump({"schema_version": 1, "rules": sorted(rules)}, output)
            output.write("\n")


def main():
    """Qualify the compiled analyzer against compiler contexts and independent rule fixtures."""
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("--cross-target")
    parser.add_argument("--suite", choices=("complete", "compiler", "policy"), default="complete")
    parser.add_argument("--rule-results", type=Path, help="write the rule IDs after their compiler fixtures pass")
    parser.add_argument("--sdk-use-sites", type=Path, help="retain compiler results for the actual staged SDK workspaces")
    args = parser.parse_args()
    if args.suite == "policy" and args.cross_target:
        parser.error("The cross target belongs to the compiler suite")
    if args.sdk_use_sites and args.suite != "complete":
        parser.error("The staging SDK checks belong to the complete qualifier")
    binary = args.binary.resolve()
    with tempfile.TemporaryDirectory(prefix="ng-semantic-qualification-") as owned:
        workspace = Path(owned).resolve()
        channel = subprocess.check_output(["rustup", "show", "active-toolchain"], cwd=ROOT, text=True).split()[0]
        env = {**os.environ, "CARGO_TARGET_DIR": str(workspace / "target"), "RUSTUP_TOOLCHAIN": channel}
        print(subprocess.check_output(["rustc", "--version"], cwd=workspace, env=env, text=True).strip())
        if args.sdk_use_sites:
            verify_sdk_use_sites(binary, args.sdk_use_sites, channel)
        if args.suite == "policy":
            write_rules(args.rule_results, verify_policy_fixtures(binary, workspace, env))
            return
        materialize(BASE, workspace)
        subprocess.run(["cargo", "generate-lockfile", "--offline"], cwd=workspace, env=env,
                       check=True, timeout=45)
        subprocess.run(["cargo", "check", "--locked", "--offline", "--workspace"], cwd=workspace, env=env,
                       check=True, timeout=85)
        case = "tests::forwarding_adjustments_are_observable"
        behavior = cargo_output(workspace, env, "test", "--locked", "--offline",
                                "-p", "p01_semantic_consumer", "--lib", case, "--", "--exact")
        assert behavior.returncode == 0, behavior.stderr.decode()
        assert f"test {case} ... ok".encode() in behavior.stdout.splitlines(), behavior.stdout
        assert b"test result: ok. 1 passed; 0 failed; 0 ignored;" in behavior.stdout

        file = "consumer/src/lib.rs"
        source = (workspace / file).read_bytes()
        module_query = {"kind": "crate_modules"}
        consumer = {"file": file, "queries": [
            query(source, "renamed::definition::Anchor", "resolve_path"),
            query(source, "crate::shadow::Anchor", "resolve_path"),
            query(source, "include", "expand_macro"),
            query(source, "generated_export", "expand_macro"),
            query(source, "emit_qualified_item", "expand_macro"),
            module_query,
            query(source, "renamed::definition::Anchor.status()", "resolve_method"),
            query(source, "shadow::Anchor.status()", "resolve_method"),
            query(source, "Option<(&'static Foreign, [crate::shadow::Anchor; 2])>", "resolve_type"),
            query(source, "Option<<T as renamed::definition::Select>::Output>", "resolve_type"),
            query(source, "impl renamed::definition::Status + Copy", "resolve_type"),
            query(source, "impl renamed::definition::Status", "resolve_type"),
            query(source, "&'a (dyn renamed::definition::Status + Send)", "resolve_type"),
            query(source, "&'static dyn Send", "resolve_type"),
            query(source, "nested_generated_export", "expand_macro"),
            query(source, "import_size_of", "expand_macro"),
            query(source, "#[shapes::expose_attribute]\npub const ATTRIBUTE_MARKER: u32 = 3;", "expand_attribute"),
            query(source, "#[derive(shapes::ExposeImport, shapes::NoAdditionalItems)]", "expand_derive"),
            query(source, "renamed::definition::Anchor::CODE", "resolve_path"),
            query(source, "shadow::Anchor::CODE", "resolve_path"),
            query(source, "Primary::Ready", "resolve_path"),
            query(source, "Secondary::Ready", "resolve_path"),
            query(source, "<Foreign as renamed::definition::Select>::Output", "resolve_path"),
            query(source, "attributed_macro", "expand_macro"),
            query(source, "generic_adapter(crate::shadow::Anchor)", "resolve_call"),
            query(source, "pointer(crate::shadow::Anchor)", "resolve_call"),
            query(source, "Marker(crate::shadow::Anchor)", "resolve_call"),
        ]}
        body_fixtures = (
            "pub fn direct_forward(value: shadow::Anchor) -> Option<shadow::Anchor> {\n    generic_adapter(value)\n}",
            "pub fn reordered_forward(left: usize, right: usize) -> usize {\n    choose(right, left)\n}",
            "pub async fn tail_await(value: usize) -> usize {\n    async_identity(value).await\n}",
            "pub fn adjusted_forward(value: &String) -> usize {\n    text_bytes(value)\n}",
            "pub fn with_owner(value: shadow::Anchor, owner: String) -> Option<shadow::Anchor> {\n"
            "    let result = generic_adapter(value);\n    drop(owner);\n    result\n}",
        )
        consumer["queries"].extend(query(source, body, "inspect_function_body") for body in body_fixtures)
        consumer["queries"].append(query(source, "value.unwrap_or(17)", "resolve_method"))
        consumer["queries"].extend(query(source, body, "inspect_function_body") for body in (
            "pub fn via_self(&self, value: usize) -> usize {\n        self.add(value)\n    }",
            "pub fn via_parameter(counter: Counter, value: usize) -> usize {\n    counter.add(value)\n}",
        ))
        reborrow_cases = (
            ("same_shared_forward", "bounded_bytes", (3, 3)),
            ("overloaded_forward", "text_bytes", (1, 0)),
            ("unsized_forward", "bounded_bytes", (3, 2)),
        )
        consumer["queries"].extend(function_query(source, name, associated=False)
                                   for name, _, _ in reborrow_cases)
        nominal = "nominal/src/lib.rs"
        shared = "consumer/src/shared.rs"
        binding_file = "consumer/src/context_binding.rs"
        shared_query = {"file": shared, "queries": [{"kind": "module_contexts"}]}
        binding_query = {"file": binding_file, "queries": [
            {"kind": "resolve_module_binding", "name": "Selected"},
            {"kind": "module_contexts"},
            {"kind": "resolve_module_binding", "name": "DoesNotExist", "expect": "absent"},
            {"kind": "resolve_module_binding", "name": "feature_only_binding", "expect": "absent"},
        ]}
        inputs = {
            "workspace": str(workspace),
            "files": [consumer, {"file": nominal, "queries": [module_query]}, shared_query, binding_query],
        }
        result = invoke(binary, inputs, env)
        if result.returncode != 0:
            raise RuntimeError(result.stderr.decode())
        output = json.loads(result.stdout)
        assert [batch["file"] for batch in output["files"]] == [file, nominal, shared, binding_file]
        assert output["files"][1]["results"][0]["crate_root"].endswith("/nominal/src/lib.rs")
        contexts = output["files"][2]["results"][0]["contexts"]
        assert [row["segments"] for row in contexts] == [["first_view"], ["second_view"]]
        assert all(row["crate_root"].endswith("/consumer/src/lib.rs") and row["edition"] == "2021"
                   and "p01_generated" in row["cfg_flags"] for row in contexts)
        present, mapped_contexts, missing, feature_only = output["files"][3]["results"]
        assert present["kind"] == "module_bindings"
        mapped_bindings = present["contexts"]
        expected_contexts = [{k: v for k, v in item.items() if k != "bindings"} for item in mapped_bindings]
        assert mapped_contexts == {"kind": "module_contexts", "contexts": expected_contexts}
        for row, name in ((missing, "DoesNotExist"), (feature_only, "feature_only_binding")):
            assert row == {"kind": "module_binding_absent", "name": name, "contexts": expected_contexts}, row
        assert [row["segments"] for row in mapped_bindings] == [["left", "body"], ["right", "body"]]
        for owner, row in zip(("left", "right"), mapped_bindings):
            assert {item["definition"] for item in row["bindings"]} == {f"{owner}::LocalType"}, row
            assert [item["namespace"] for item in row["bindings"]] == ["type", "value"], row
        rows = output["files"][0]["results"]
        assert len(rows) == 35 + len(reborrow_cases)
        assert rows[0]["definition"] == "definition::Anchor"
        assert rows[0]["crate_root"].endswith("/nominal/src/lib.rs")
        assert rows[1]["definition"] == "shadow::Anchor"
        assert rows[1]["crate_root"].endswith("/consumer/src/lib.rs")
        (included,) = rows[2]["expansions"]
        (forwarded,) = rows[3]["expansions"]
        (procedural,) = rows[4]["expansions"]
        assert included["output_bytes"] > 0 and not included["imports"]
        assert [hit["visibility"] for hit in forwarded["imports"]] == ["pub"]
        assert forwarded["definition_source"]["path"].endswith("/consumer/src/lib.rs")
        assert procedural["output_bytes"] > 0 and not procedural["imports"]
        assert procedural["definition_source"]["path"].endswith("/shapes/src/lib.rs")
        modules = {tuple(row["segments"]): row["source_file"] for row in rows[5]["modules"]}
        assert modules[("first_view",)].endswith("/consumer/src/shared.rs")
        assert modules[("second_view",)] == modules[("first_view",)]
        assert ("only_with_feature",) not in modules
        assert (rows[6]["owner"], rows[6]["definition"], rows[6]["name"]) == (
            "trait", "definition::Status", "status"
        )
        assert (rows[7]["owner"], rows[7]["definition"], rows[7]["name"]) == (
            "inherent", "shadow::Anchor", "status"
        )
        nested = {entry["definition"]: entry["crate_root"] for entry in rows[8]["nominal_types"]}
        assert set(nested) == {"definition::Anchor", "option::Option", "shadow::Anchor"}, nested
        assert nested["definition::Anchor"].endswith("/nominal/src/lib.rs")
        assert nested["shadow::Anchor"].endswith("/consumer/src/lib.rs")
        assert not rows[8]["projection_traits"]
        assert [entry["definition"] for entry in rows[9]["nominal_types"]] == ["option::Option"]
        assert [entry["definition"] for entry in rows[9]["projection_traits"]] == ["definition::Select"]
        assert rows[9]["projection_traits"][0]["crate_root"].endswith("/nominal/src/lib.rs")
        sync_traits = {entry["definition"] for entry in rows[10]["principal_and_opaque_traits"]}
        async_traits = {entry["definition"] for entry in rows[11]["principal_and_opaque_traits"]}
        assert sync_traits == {"definition::Status", "marker::Copy", "marker::Sized"}, sync_traits
        assert async_traits == {"definition::Status", "marker::Sized"}, async_traits
        written_sync_bounds = {entry["definition"] for entry in rows[10]["explicit_trait_bounds"]}
        assert written_sync_bounds == {"definition::Status", "marker::Copy"}, written_sync_bounds
        direct_dyn_bounds = {entry["definition"] for entry in rows[12]["explicit_trait_bounds"]}
        assert direct_dyn_bounds == {"definition::Status", "marker::Send"}, direct_dyn_bounds
        auto_only = {entry["definition"] for entry in rows[13]["explicit_trait_bounds"]}
        assert auto_only == {"marker::Send"}, auto_only
        outer, inner = rows[14]["expansions"]
        assert outer["parent_expansion"] is None and not outer["imports"]
        assert inner["parent_expansion"] == 0 and inner["definition"] == "generated_export"
        assert [hit["visibility"] for hit in inner["imports"]] == ["pub"]
        for expansion, prefix in [(outer, b"macro_rules! nested_generated_export"),
                                  (inner, b"macro_rules! generated_export")]:
            definition = expansion["definition_source"]
            assert definition["path"].endswith("/consumer/src/lib.rs")
            start, end = (definition["span"][key] for key in ("start", "end"))
            assert source[start:end].startswith(prefix)
        (local_import,) = rows[15]["expansions"]
        (finding,) = local_import["imports"]
        assert finding["visibility"] is None and finding["block_scoped"] is True
        (attribute,) = rows[16]["expansions"]
        assert attribute["definition"] == "expose_attribute", attribute
        assert attribute["definition_source"]["path"].endswith("/shapes/src/lib.rs")
        assert [hit["visibility"] for hit in attribute["imports"]] == ["pub"]
        derives = {row["definition"]: row for row in rows[17]["expansions"]}
        assert set(derives) == {"ExposeImport", "NoAdditionalItems"}, derives
        assert [hit["visibility"] for hit in derives["ExposeImport"]["imports"]] == ["pub(crate)"]
        assert not derives["NoAdditionalItems"]["imports"]
        scoped_items = [entry["definition"] for entry in rows[18:23]]
        assert scoped_items == [
            "definition::Anchor::CODE", "shadow::Anchor::CODE", "Primary::Ready", "Secondary::Ready",
            "definition::Select::Output",
        ], scoped_items
        assert rows[18]["crate_root"].endswith("/nominal/src/lib.rs")
        assert rows[19]["crate_root"].endswith("/consumer/src/lib.rs")
        authored, replaced = rows[23]["expansions"]
        assert authored["definition"] == "attributed_macro" and not authored["imports"]
        assert replaced["parent_expansion"] == 0 and replaced["definition"] == "replace_fixture"
        assert [item["visibility"] for item in replaced["imports"]] == ["pub"]
        direct, indirect, constructor = rows[24:27]
        assert direct["callee"]["kind"] == "function"
        assert direct["callee"]["definition"] == "definition::wrapped"
        assert direct["callee"]["crate_root"].endswith("/nominal/src/lib.rs")
        assert indirect["callee"] == {"kind": "function_pointer"}
        for call in (direct, indirect):
            assert [item["definition"] for item in call["parameters"][0]["nominal_types"]] == ["shadow::Anchor"]
            assert {item["definition"] for item in call["output"]["nominal_types"]} == {"shadow::Anchor", "option::Option"}
        assert constructor["callee"]["kind"] == "tuple_constructor"
        assert constructor["callee"]["definition"] == "Marker"
        forwarding, reordered, awaited, adjusted, retained = [row["body"] for row in rows[27:32]]
        assert forwarding["kind"] == "single_tail_call" and forwarding["positional_parameters"]
        assert forwarding["callee"]["definition"] == "definition::wrapped"
        assert not forwarding["awaited"] and forwarding["arguments_with_adjustments"] == 0
        assert reordered["kind"] == "single_tail_call" and not reordered["positional_parameters"]
        assert awaited["kind"] == "single_tail_call" and awaited["awaited"] and awaited["positional_parameters"]
        assert adjusted["positional_parameters"] and adjusted["arguments_with_adjustments"] == 1
        assert adjusted["same_shared_reference_reborrows"] == 0
        assert retained == {"kind": "other", "statements": 2}
        attributed_method = rows[32]
        assert attributed_method["definition"] == "option::Option" and attributed_method["name"] == "unwrap_or"
        expanded = attributed_method["expanded_span"]
        assert expanded["start"] < expanded["end"]
        for row, binding in zip(rows[33:35], ("self_parameter", "first_parameter")):
            result = row["body"]
            assert result["kind"] == "single_tail_call" and result["positional_parameters"]
            assert result["callee"]["definition"] == "Counter::add"
            assert result["receiver"]["binding"] == binding
        assert rows[34]["body"]["receiver"]["adjusted"] is True
        assert rows[34]["body"]["same_shared_reference_reborrows"] == 0
        for row, (name, callee, counts) in zip(rows[35:], reborrow_cases, strict=True):
            body = row["body"]
            assert row["definition"] == name and row["association"] == "free", row
            assert Path(row["crate_root"]) == workspace / file, row
            assert body["kind"] == "single_tail_call" and body["positional_parameters"], body
            assert not body["awaited"] and not body["return_adjusted"] and "receiver" not in body, body
            assert body["callee"] == {
                "kind": "function", "definition": callee, "crate_root": str(workspace / file),
            }, body
            assert (body["arguments_with_adjustments"],
                    body["same_shared_reference_reborrows"]) == counts, body
        print("FD005: 3/3 shared reborrows, 1/0 overloaded deref, 3/2 array unsizing; exact libtest passed")
        checked_feature = cargo_output(workspace, env, "check", "--locked", "--offline",
                                       "--workspace", "--features", "extra-module")
        assert checked_feature.returncode == 0, checked_feature.stderr.decode()
        features = {
            **inputs, "files": [{"file": file, "queries": [module_query]}, shared_query,
                                {"file": binding_file, "queries": [{"kind": "module_contexts"}]}],
            "features": ["extra-module"],
        }
        with_feature = invoke(binary, features, env)
        assert with_feature.returncode == 0, with_feature.stderr.decode()
        feature_output = json.loads(with_feature.stdout)["files"]
        assert ["only_with_feature"] in [
            item["segments"]
            for item in feature_output[0]["results"][0]["modules"]
        ]
        enabled_contexts = feature_output[1]["results"][0]["contexts"]
        assert [row["segments"] for row in enabled_contexts] == [["first_view"], ["second_view"], ["third_view"]]
        assert all("extra-module" in row["cfg_values"]["feature"] for row in enabled_contexts)
        enabled_bindings = feature_output[2]["results"][0]["contexts"]
        assert [row["segments"] for row in enabled_bindings] == [["left", "body"], ["right", "body"]]
        assert all("extra-module" in row["cfg_values"]["feature"] for row in enabled_bindings)
        empty = invoke(binary, {**inputs, "files": [{"file": file, "queries": []}]}, env)
        assert empty.returncode != 0 and b"at least one query" in empty.stderr
        bad = {**inputs, "files": [{"file": file, "queries": [
            {"kind": "expand_macro", "span": {"start": 0, "end": 1}}
        ]}]}
        unsupported = invoke(binary, bad, env)
        assert unsupported.returncode != 0 and b"macro invocation at the requested byte offsets" in unsupported.stderr
        ambiguous_query = {
            **inputs, "files": [{"file": shared, "queries": [
                query((workspace / shared).read_bytes(), "crate::shadow::Anchor", "resolve_path")
            ]}],
        }
        unresolved_context = invoke(binary, ambiguous_query, env)
        assert unresolved_context.returncode != 0 and b"multiple Rust module contexts" in unresolved_context.stderr
        unbound = {**inputs, "files": [{"file": binding_file, "queries": [
            {"kind": "resolve_module_binding", "name": "DoesNotExist"},
        ]}]}
        missing_binding = invoke(binary, unbound, env)
        assert missing_binding.returncode != 0 and b"no resolved binding" in missing_binding.stderr
        for request, name, diagnostic in (
            (inputs, "Selected", b"unexpectedly has a resolved binding"),
            (features, "feature_only_binding", b"Module right::body unexpectedly has a resolved binding"),
            (inputs, "Selected::Invalid", b"Expected one Rust binding identifier"),
        ):
            refused = invoke(binary, {**request, "files": [{"file": binding_file, "queries": [
                {"kind": "resolve_module_binding", "name": name, "expect": "absent"},
            ]}]}, env)
            assert refused.returncode != 0 and not refused.stdout and diagnostic in refused.stderr, refused.stderr

        if args.cross_target:
            verify_cross_target(binary, workspace, env, args.cross_target)

        # A build-script failure must not be consumed as a successful semantic report.
        (workspace / "consumer/build.rs").write_text('fn main() { std::process::exit(72); }\n')
        failure = invoke(binary, inputs, env)
        assert failure.returncode != 0 and b"build scripts did not finish successfully" in failure.stderr
        results = sum(len(batch["results"]) for batch in output["files"])
        print(f"{results} compiler-resolved results for four files, 2/3 shared module contexts, "
              "1 feature transition, 8 rejected requests")
        rules = ["FD005"]
        if args.suite == "complete":
            rules.extend(verify_policy_fixtures(binary, workspace, env))
        write_rules(args.rule_results, rules)


if __name__ == "__main__":
    main()
