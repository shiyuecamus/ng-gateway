#!/usr/bin/env python3
"""Build and seal the pinned, independently implemented loopback reference."""

import argparse
import hashlib
import io
import json
import os
from pathlib import Path
import shutil
import subprocess
import tarfile
from xml.etree import ElementTree


def digest(path):
    """Bind an actual file rather than only its parent assembly's identity."""
    return hashlib.sha256(path.read_bytes()).hexdigest()


def run(command, cwd, environment, log):
    """Retain each terminal exit and complete diagnostic output."""
    with log.open("w") as output:
        result = subprocess.run(command, cwd=cwd, env=environment,
                                stdout=output, stderr=subprocess.STDOUT,
                                check=False)
    if result.returncode:
        raise RuntimeError("Reference build failed: " + str(log))
    return {"command": command, "exit_code": result.returncode, "log": str(log)}


def main():
    """Copy a verified original, apply audited changes, then freeze all artifacts."""
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--source", required=True, type=Path,
                        help="Clean checkout of the pinned original reference")
    parser.add_argument("--dotnet", required=True, type=Path,
                        help="Pinned SDK executable; never changes the user's PATH")
    parser.add_argument("--output", required=True, type=Path,
                        help="New owned build directory; must not already exist")
    arguments = parser.parse_args()
    fixture = Path(__file__).resolve().parent
    source = arguments.source.resolve()
    dotnet = arguments.dotnet.resolve()
    output = arguments.output.resolve()
    configuration = json.loads((fixture / "qualification.json").read_text())
    commit = subprocess.check_output(["git", "-C", str(source), "rev-parse", "HEAD"], text=True).strip()
    status = subprocess.check_output(["git", "-C", str(source), "status", "--porcelain"], text=True)
    if commit != configuration["commit"] or status:
        raise RuntimeError("Reference source is not the clean pinned commit")
    if subprocess.check_output([str(dotnet), "--version"], text=True).strip() != configuration["sdk_version"]:
        raise RuntimeError("Reference SDK version differs from the qualification")
    if output.exists():
        raise RuntimeError("Refusing to replace an existing reference build")
    for name, expected in configuration["files"].items():
        if digest(source / name) != expected["original"]:
            raise RuntimeError("Original reference source differs: " + name)
    output.mkdir(parents=True)
    qualified = output / "source"
    qualified.mkdir()
    archive = subprocess.check_output(["git", "-C", str(source), "archive", "HEAD"])
    with tarfile.open(fileobj=io.BytesIO(archive)) as packed:
        for member in packed:
            if Path(member.name).is_absolute() or ".." in Path(member.name).parts:
                raise RuntimeError("Invalid reference archive path")
            target = qualified / member.name
            if member.isdir():
                target.mkdir(parents=True, exist_ok=True)
            elif member.isfile():
                target.parent.mkdir(parents=True, exist_ok=True)
                with packed.extractfile(member) as content:
                    target.write_bytes(content.read())
            else:
                raise RuntimeError("Reference archive must contain ordinary files")
    environment = dict(os.environ, DOTNET_CLI_TELEMETRY_OPTOUT="1", DOTNET_NOLOGO="1")
    patch = str(fixture / "qualification.patch")
    subprocess.run(["git", "apply", "--check", patch], cwd=qualified, check=True)
    subprocess.run(["git", "apply", patch], cwd=qualified, check=True)
    for name, expected in configuration["files"].items():
        if digest(qualified / name) != expected["qualified"]:
            raise RuntimeError("Qualified reference source differs: " + name)
    host = output / "host"
    host.mkdir()
    shutil.copy2(fixture / "Program.cs", host / "Program.cs")
    projects = ["EthernetIPSharp.Cip", "EthernetIPSharp.Logix", "EthernetIPSharp.Protocol"]
    project = host / "TemplatePeer.csproj"
    document = ElementTree.Element("Project", {"Sdk": "Microsoft.NET.Sdk"})
    properties = ElementTree.SubElement(document, "PropertyGroup")
    for key, value in {"OutputType": "Exe", "TargetFramework": "net8.0", "ImplicitUsings": "enable", "Nullable": "enable"}.items():
        ElementTree.SubElement(properties, key).text = value
    references = ElementTree.SubElement(document, "ItemGroup")
    for name in projects:
        ElementTree.SubElement(references, "ProjectReference", {"Include": str(qualified / "src" / name / (name + ".csproj"))})
    ElementTree.ElementTree(document).write(project, encoding="unicode")
    steps = []
    steps.append(run([str(dotnet), "restore", str(project), "--disable-parallel", "--ignore-failed-sources"], output, environment, output / "restore.log"))
    steps.append(run([str(dotnet), "build", str(project), "-c", "Release", "--no-restore", "--nologo", "-v:q", "-m:1"], output, environment, output / "build.log"))
    artifacts = output / "artifacts"
    shutil.copytree(host / "bin/Release/net8.0", artifacts)
    shutil.copy2(fixture / "UPSTREAM-LICENSE", artifacts / "UPSTREAM-LICENSE")
    files = {str(path.relative_to(artifacts)): digest(path) for path in sorted(artifacts.rglob("*")) if path.is_file()}
    cohort = hashlib.sha256(json.dumps(files, sort_keys=True).encode()).hexdigest()
    manifest = {
        "qualified": {"directory": str(artifacts), "files": files, "cohort": cohort},
        "toolchain": {"dotnet": str(dotnet), "sha256": digest(dotnet), "version": configuration["sdk_version"]},
        "source": {"commit": commit, "program_sha256": digest(host / "Program.cs"), "qualification_sha256": digest(fixture / "qualification.json"), "patch_sha256": digest(fixture / "qualification.patch")},
        "scope": configuration["scope"], "steps": steps,
    }
    destination = output / "reference-manifest.json"
    destination.write_text(json.dumps(manifest, indent=2) + "\n")
    print(json.dumps({"manifest": str(destination), "cohort": cohort, "artifacts": len(files)}))


if __name__ == "__main__":
    main()
