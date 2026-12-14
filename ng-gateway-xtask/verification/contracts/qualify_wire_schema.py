#!/usr/bin/env python3
"""Cross-check directional Rust schemas with the locked TypeScript consumer."""

import argparse
import json
import os
from pathlib import Path
import re
import subprocess
import sys

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from evidence import ROOT, digest, require
from fixture_inputs import materialize

FIXTURE = ROOT / "ng-gateway-xtask/tests/fixtures/policy/CT007/directional_schema"
SCHEMA_FILES = ("input.schema.json", "output.schema.json", "response.json")
TYPE_FILES = ("input.d.ts", "output.d.ts")


def qualify(output):
    """Execute Serde, schema validation and real positive and negative TypeScript builds."""
    output.parent.mkdir(parents=True, exist_ok=True)
    output.mkdir()
    workspace = output / "fixture"
    sources = materialize(FIXTURE, workspace)
    env = {**os.environ, "CI": "true", "CARGO_INCREMENTAL": "0"}
    env.setdefault("CARGO_TARGET_DIR", str(workspace / "target"))

    def run(name, command, *, code=0, **additional):
        process = subprocess.run(command, cwd=workspace, env={**env, **additional},
                                 capture_output=True, timeout=180, check=False)
        (output / f"{name}.stdout").write_bytes(process.stdout)
        (output / f"{name}.stderr").write_bytes(process.stderr)
        require(process.returncode == code,
                f"{name} exited {process.returncode}, expected {code}; see {output}")
        return process.stdout.decode()

    versions = {
        "rustc": run("rustc", ["rustc", "--version"]).strip(),
        "node": run("node", ["node", "--version"]).strip(),
        "pnpm": run("pnpm", ["pnpm", "--version"]).strip(),
    }
    require(versions["pnpm"] == "10.28.2", "Unexpected pnpm version on the TypeScript fixture")
    run("fetch", ["cargo", "fetch", "--locked"])
    run("install", ["pnpm", "install", "--frozen-lockfile", "--ignore-scripts"])
    run("format", ["cargo", "fmt", "--", "--check"])
    run("clippy", ["cargo", "clippy", "--locked", "--offline", "--all-targets", "-j", "2",
                   "--", "-D", "warnings"])
    normal = run("production-tree", ["cargo", "tree", "--locked", "--offline", "-e", "normal",
                                    "--prefix", "none", "--format", "{p}"])
    require(not any("schemars" in line for line in normal.splitlines()),
            "Schema tooling leaked into the normal Rust dependency closure")
    profiles = (("schema", "types"), ("schema-repeat", "types-repeat"))
    for schemas, declarations in profiles:
        results = run(schemas, ["cargo", "test", "--locked", "--offline", "--lib", "-j", "2",
                               "--", "--exact", "tests::emits_directional_wire_and_runs_real_serde"],
                      NG_FOUNDATION_CT007_SCHEMA_OUTPUT=str(workspace / schemas))
        require("test tests::emits_directional_wire_and_runs_real_serde ... ok" in results,
                "Rust wire and schema fixture ran zero selected tests")
        run(declarations, ["node", "generate.mjs", schemas, declarations])
    generated = {}
    for first, second, files in (("schema", "schema-repeat", SCHEMA_FILES),
                                 ("types", "types-repeat", TYPE_FILES)):
        for file in files:
            expected, actual = (workspace / directory / file for directory in (first, second))
            require(expected.read_bytes() == actual.read_bytes() and expected.stat().st_size > 0,
                    f"Directional wire output changed between independent runs: {file}")
            generated[f"{first}/{file}"] = digest(expected)

    tsc = ["pnpm", "exec", "tsc", "--noEmit", "--strict", "--exactOptionalPropertyTypes",
           "--pretty", "false", "--target", "ES2022", "--module", "NodeNext"]
    versions["typescript"] = run("typescript", ["pnpm", "exec", "tsc", "--version"]).strip()
    run("typescript-positive", [*tsc, "positive.ts"])
    negative = run("typescript-negative", [*tsc, "negative.ts"], code=2)
    observed = re.findall(r"negative\.ts\((\d+),\d+\): error TS(\d+): ([^\n]+)", negative)
    expected = [
        ("5", "2353", "'committed'"),
        ("8", "2322", "number"),
        ("11", "2561", "'expectedRevision'"),
        ("14", "2353", "'reason'"),
    ]
    require(len(observed) == len(expected) and all(
        (line, code) == (want_line, want_code) and fragment in message
        for (line, code, message), (want_line, want_code, fragment) in zip(observed, expected)
    ), f"TypeScript rejected unexpected locations or symbols; see {output}")
    for name, expected_hash in sources.items():
        require(digest(FIXTURE / name) == expected_hash
                and digest(workspace / name) == expected_hash,
                f"Wire fixture was changed during validation: {name}")
    report = {
        "rule": "CT007",
        "scope": "independent_directional_wire_fixture",
        "tool_versions": versions,
        "sources_sha256": sources,
        "outputs_sha256": generated,
        "typescript_rejections": observed,
    }
    (output / "report.json").write_text(json.dumps(report, indent=2) + "\n")
    print("CT007: official Serde, two JSON Schema directions and four precise TypeScript rejections passed")


def main():
    """Retain the independently generated artifacts and native tool outputs."""
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("output", type=Path)
    args = parser.parse_args()
    try:
        qualify(args.output.resolve())
    except (OSError, ValueError, subprocess.SubprocessError) as error:
        parser.exit(1, f"Schema wire qualification failed: {error}\n")


if __name__ == "__main__":
    sys.exit(main())
