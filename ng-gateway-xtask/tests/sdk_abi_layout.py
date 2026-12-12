#!/usr/bin/env python3.13
"""Compare the public C layout with the actual SDK library from a Cargo build."""

import argparse
import json
import re
import subprocess
import sys
from pathlib import Path
from tempfile import TemporaryDirectory

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "verification"))
from build_receipt import build_events
from check import ROOT, digest, require

SDK = ROOT / "ng-gateway-sdk"
HEADER = SDK / "abi" / "ng_gateway_plugin_v3.h"
ABI = SDK / "src" / "ffi" / "abi.rs"


def layout_sources():
    """Require both declarations to cover each exported structure and field."""
    types = set(re.findall(r"(?ms)^typedef struct(?: \w+)?\s*\{.*?^\}\s+(Ng\w+);", HEADER.read_text()))
    fields = {
        name: re.findall(r"(?m)^\s*pub\s+(\w+)\s*:", body)
        for name, body in re.findall(r"(?ms)^pub struct (Ng\w+)\s*\{(.*?)^\}", ABI.read_text())
    }
    require(types and types == fields.keys(), "The exported C structures differ from the Rust ABI")
    exported_status = set(re.findall(r"(?m)^#define (NG_STATUS_[A-Z0-9_]+)\s+", HEADER.read_text()))
    rust_status = set(re.findall(r"(?m)^pub const (NG_STATUS_[A-Z0-9_]+): u32 =", ABI.read_text()))
    require(exported_status and exported_status == rust_status, "The exported C status codes differ from the Rust ABI")
    c = [
        '#include "ng_gateway_plugin_v3.h"',
        "#include <stddef.h>",
        "#include <stdio.h>",
        "_Static_assert(_Generic(((NgControlBindingReceiver*)0)->diagnostic,",
        'uint32_t (*)(void*, NgByteSlice): 1, default: 0), "diagnostic callback ABI");',
        "int main(void) {",
    ]
    rust = [
        "use ng_gateway_sdk::ffi::abi::{" + ", ".join(sorted(set(fields) | rust_status)) + "};",
        "use std::{ffi::c_void, hint::black_box, mem::{align_of, offset_of, size_of}};",
        'fn diagnostic(receiver: &NgControlBindingReceiver) -> Option<unsafe extern "C" fn(*mut c_void, NgByteSlice) -> u32> {',
        "    receiver.diagnostic",
        "}",
        "fn main() {",
        "    black_box(diagnostic);",
    ]
    for name, members in sorted(fields.items()):
        c.append(f'printf("{name} %zu %zu", sizeof({name}), _Alignof({name}));')
        rust.append(f'print!("{name} {{}} {{}}", size_of::<{name}>(), align_of::<{name}>());')
        for member in members:
            c_name = "namespace_" if (name, member) == ("NgNsdOriginalIdentity", "namespace") else member
            c.append(f'printf(" %zu", offsetof({name}, {c_name}));')
            rust.append(f'print!(" {{}}", offset_of!({name}, {member}));')
        c.append('puts("");')
        rust.append("println!();")
    for code in sorted(exported_status):
        c.append(f'printf("{code} %u\\n", (unsigned){code});')
        rust.append(f'println!("{code} {{}}", {code});')
    c.extend(("return 0;", "}"))
    rust.append("}")
    return c, rust, {"structures": len(fields), "field_offsets": sum(map(len, fields.values())), "status_codes": len(exported_status)}


def verify(events, directory):
    """Select actual SDK library artifacts and compare their native representations."""
    libraries = {
        Path(file)
        for row in build_events(events)
        if row["reason"] == "compiler-artifact"
        and not row["profile"]["test"]
        and row["target"]["name"] == "ng_gateway_sdk"
        and Path(row["manifest_path"]) == SDK / "Cargo.toml"
        for file in row["filenames"]
        if Path(file).suffix == ".rlib"
    }
    require(libraries, "The successful Cargo build lacks a production SDK library")
    require(
        all(library.is_file() and library.resolve(strict=True) == library for library in libraries),
        "An SDK artifact is absent or redirected",
    )
    inputs = {file: digest(file) for file in (HEADER, ABI, events, *libraries)}
    c, rust, counts = layout_sources()
    c_source = directory / "layout.c"
    rust_source = directory / "layout.rs"
    c_source.write_text("\n".join(c) + "\n")
    rust_source.write_text("\n".join(rust) + "\n")
    c_program = directory / "layout-c"
    rust_program = directory / "layout-rust"
    subprocess.run(
        ["cc", "-std=c11", "-Wall", "-Werror", "-I", str(HEADER.parent), str(c_source), "-o", str(c_program)],
        check=True,
        timeout=30,
    )
    native = subprocess.check_output([str(c_program)], text=True, timeout=15).splitlines()
    codes = [int(line.split()[1]) for line in native if line.startswith("NG_STATUS_")]
    require(len(codes) == len(set(codes)) == counts["status_codes"], "C status codes repeat a wire value")
    for library in sorted(libraries):
        deps = library.parent if library.parent.name == "deps" else library.parent / "deps"
        subprocess.run(
            [
                "rustc",
                "--edition=2021",
                "-D",
                "warnings",
                "-C",
                "panic=abort",
                "-C",
                "lto=fat",
                "-L",
                f"dependency={deps}",
                "--extern",
                f"ng_gateway_sdk={library}",
                str(rust_source),
                "-o",
                str(rust_program),
            ],
            cwd=ROOT,
            check=True,
            timeout=45,
        )
        compiled = subprocess.check_output([str(rust_program)], text=True, timeout=15).splitlines()
        require(len(compiled) == len(native) == counts["structures"] + counts["status_codes"], "Incomplete executed ABI layout output")
        for c_layout, rust_layout in zip(native, compiled, strict=True):
            require(c_layout == rust_layout, f"ABI layout differs: C {c_layout}, Rust {rust_layout}")
    require(
        all(digest(file) == checksum for file, checksum in inputs.items()), "ABI verification inputs changed"
    )
    return {
        **counts,
        "header_sha256": inputs[HEADER],
        "rust_abi_sha256": inputs[ABI],
        "cargo_events_sha256": inputs[events],
        "libraries_sha256": sorted(inputs[file] for file in libraries),
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("cargo_events", type=Path)
    args = parser.parse_args()
    try:
        with TemporaryDirectory(prefix="phase01-sdk-layout-") as directory:
            result = verify(args.cargo_events.resolve(strict=True), Path(directory))
        print(json.dumps(result))
    except (KeyError, OSError, ValueError, subprocess.SubprocessError) as error:
        parser.exit(1, f"SDK ABI layout failed: {error}\n")


if __name__ == "__main__":
    main()
