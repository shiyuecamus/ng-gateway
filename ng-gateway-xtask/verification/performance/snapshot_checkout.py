"""Freeze the live product and UI sources and build an independently pinned local measurement cohort."""
import argparse
from hashlib import file_digest, sha256
import json
import os
from pathlib import Path
import platform
import shutil
import stat
import subprocess
import sys
import time

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

ROOT = Path(__file__).resolve().parents[3]
PRIVATE_ROOTS = {".git", ".hermes", ".idea", "target", "roadmap", "data", "logs", "certs", "pki", "plugins", "drivers"}
GENERATED = {"node_modules", ".turbo", ".cache", ".pnpm-store"}


def git(root, *args):
    return subprocess.check_output(["git", "--no-replace-objects", *args], cwd=root, timeout=60)


def digest(path):
    with path.open("rb") as raw:
        return file_digest(raw, "sha256").hexdigest()


def identity(value):
    return sha256(json.dumps(value, sort_keys=True, separators=(",", ":")).encode()).hexdigest()


def save(path, value):
    with path.open("x") as raw:
        json.dump(value, raw, sort_keys=True, indent=2)
        raw.write("\n")


def names(root, ui):
    raw = git(root, "ls-files", "--cached", "--others", "--exclude-standard", "-z")
    selected = []
    for entry in raw.split(b"\0"):
        if not entry:
            continue
        name = Path(os.fsdecode(entry))
        if (name.parts[0] in PRIVATE_ROOTS or not ui and name.parts[0] == "ng-gateway-ui"
                or set(name.parts) & GENERATED or name.name == ".env"
                or name.name.startswith(".env.") and name.name not in {".env.example", ".env.template"}
                or name.suffix in {".keystore", ".p12", ".key"}):
            continue
        if (root / name).is_symlink() or (root / name).is_file():
            selected.append(name)
    return sorted(selected)


def entry(root, name):
    path = root / name
    mode = path.lstat().st_mode
    if stat.S_ISLNK(mode):
        target = os.readlink(path)
        if Path(target).is_absolute() or not (path.parent / target).resolve().is_relative_to(root):
            raise ValueError(f"Source link leaves checkout: {name}")
        return {"link": target}
    if not stat.S_ISREG(mode):
        raise ValueError(f"Unexpected product input: {name}")
    return {"sha256": digest(path), "executable": bool(mode & 0o111)}


def checkout_digest(root, *, ui):
    """Hash the file contents and executable bits of a live deliverable tree."""
    return identity({str(name): entry(root, name) for name in names(root, ui)})


def copy_checkout(source, target, ui):
    head = git(source, "rev-parse", "HEAD").decode().strip()
    git(source, "clone", "--quiet", "--shared", "--no-tags", "--no-checkout", str(source), str(target))
    git(target, "read-tree", head)
    if git(target, "rev-parse", "HEAD").decode().strip() != head:
        raise ValueError("Local measurement clone selected another revision")
    snapshot = {}
    for name in names(source, ui):
        original, output = source / name, target / name
        info = entry(source, name)
        output.parent.mkdir(parents=True, exist_ok=True)
        if "link" in info:
            output.symlink_to(info["link"])
        else:
            shutil.copyfile(original, output)
            output.chmod(0o555 if info["executable"] else 0o444)
        if entry(target, name) != info:
            raise ValueError(f"Source changed during copy: {name}")
        snapshot[str(name)] = info
    return {"head": head, "files": snapshot, "sha256": identity(snapshot)}


def verify_tree(source, info, ui):
    actual = {str(name): entry(source, name) for name in names(source, ui)}
    if actual != info["files"] or git(source, "rev-parse", "HEAD").decode().strip() != info["head"]:
        changed = sorted(k for k in actual.keys() | info["files"].keys() if actual.get(k) != info["files"].get(k))
        raise ValueError(f"Source snapshot changed: {changed[:12]}")


def names_from_overlay(overlay):
    selected = []
    for path in sorted(overlay.rglob("*")):
        if path.is_symlink():
            raise ValueError("Overlay must contain regular source replacements")
        if path.is_file():
            name = path.relative_to(overlay)
            if name.suffix != ".rs" or name.parts[0] not in {"ng-gateway-sdk", "ng-gateway-native"}:
                raise ValueError(f"Unexpected collection optimization source: {name}")
            selected.append(name)
    if not selected:
        raise ValueError("The candidate overlay is empty")
    return selected


def freeze(directory, base=None, overlay=None):
    tree = directory / "source"
    origin = base / "source" if base else ROOT
    product = copy_checkout(origin, tree, False)
    ui = copy_checkout(origin / "ng-gateway-ui", tree / "ng-gateway-ui", True)
    verify_tree(origin, product, False)
    verify_tree(origin / "ng-gateway-ui", ui, True)
    if base:
        recorded = json.loads((base / "source.json").read_bytes())
        if recorded["product"] != product or recorded["ui"] != ui:
            raise ValueError("The frozen comparison input differs from its manifest")
        changes = {}
        for name in names_from_overlay(overlay):
            before = product["files"].get(str(name))
            if before is None or "sha256" not in before:
                raise ValueError(f"Overlay must replace a known regular source: {name}")
            after = entry(overlay, name)
            if before == after or before["executable"] != after.get("executable"):
                raise ValueError(f"Invalid source replacement: {name}")
            output = tree / name
            output.chmod(0o600)
            shutil.copyfile(overlay / name, output)
            output.chmod(0o555 if before["executable"] else 0o444)
            if entry(tree, name) != after:
                raise ValueError(f"Overlay changed during copy: {name}")
            changes[str(name)] = {"before": before["sha256"], "after": after["sha256"]}
            product["files"][str(name)] = after
        product["sha256"] = identity(product["files"])
        save(directory / "source-delta.json", {"base": str(base), "base_manifest_sha256": digest(base / "source.json"),
                                              "changes": changes})
        verify_tree(tree, product, False)
    gitlink = git(origin, "rev-parse", f"{product['head']}:ng-gateway-ui").decode().strip()
    result = {"product": product, "ui": ui, "head_gitlink": gitlink}
    save(directory / "source.json", result)
    for checkout in (tree / "ng-gateway-ui", tree):
        for folder, children, _ in os.walk(checkout):
            children[:] = [child for child in children if child != ".git" and child != "ng-gateway-ui"]
            Path(folder).chmod(0o555)
    return result


def build(directory, source, target, recorded):
    argv = ["cargo", "build", "--locked", "--offline", "--release", "-p", "ng-gateway-bin", "-p", "ng-driver-modbus",
            "--message-format=json-render-diagnostics"]
    env = {k: v for k, v in os.environ.items() if k not in {"NG_GATEWAY_BUILD_ROOT", "NG_GATEWAY_BUILD_CONTEXT",
                                                            "CARGO_BUILD_BUILD_DIR", "RUSTC_WRAPPER", "RUSTC_WORKSPACE_WRAPPER"}}
    env.update(CARGO_TARGET_DIR=str(target), CARGO_BUILD_JOBS="2")
    events, diagnostics = directory / "cargo.jsonl", directory / "cargo.stderr"
    started = time.time_ns()
    with events.open("xb") as stdout, diagnostics.open("xb") as stderr:
        completed = subprocess.run(argv, cwd=source, env=env, stdout=stdout, stderr=stderr)
    terminal = {"argv": argv, "cwd": str(source), "target": str(target), "status": completed.returncode,
                "started_ns": started, "ended_ns": time.time_ns(), "machine": platform.machine(),
                "rustc": subprocess.check_output(["rustc", "-vV"], cwd=source, text=True).strip(),
                "cargo_events_sha256": digest(events), "diagnostics_sha256": digest(diagnostics),
                "business_snapshot": recorded["product"]["sha256"], "ui_snapshot": recorded["ui"]["sha256"],
                "lock_sha256": digest(source / "Cargo.lock"), "artifacts": {}}
    save(directory / "cargo-terminal.json", terminal)
    if completed.returncode:
        raise ValueError(f"Observed Release build exited {completed.returncode}; see {diagnostics}")
    for row in (json.loads(line) for line in events.read_bytes().splitlines()):
        if row.get("reason") != "compiler-artifact" or row["profile"]["test"]:
            continue
        manifest = Path(row["manifest_path"]).resolve()
        if manifest.is_relative_to(ROOT) and not manifest.is_relative_to(source):
            raise ValueError(f"Cargo used live product sources outside the frozen cohort: {manifest}")
        if manifest == source / "ng-gateway-bin/Cargo.toml" and row["target"]["name"] == "ng-gateway-bin":
            role, binary, expected = "host", Path(row["executable"]), []
        elif manifest == source / "ng-gateway-southward/modbus/Cargo.toml" and "cdylib" in row["target"]["crate_types"]:
            role, expected = "image", []
            (binary,) = [Path(name) for name in row["filenames"] if Path(name).suffix in (".dylib", ".so")]
        else:
            continue
        if role in terminal["artifacts"] or row["features"] != expected or not binary.is_relative_to(target / "release"):
            raise ValueError(f"Unqualified {role} Release selection")
        output = directory / binary.name
        shutil.copyfile(binary, output)
        output.chmod(0o555)
        if digest(binary) != digest(output):
            raise ValueError(f"Cargo replaced the selected {role} during copy")
        terminal["artifacts"][role] = {"path": str(output), "sha256": digest(output), "features": expected, "profile": row["profile"]}
    if terminal["artifacts"].keys() != {"host", "image"}:
        raise ValueError("Cargo did not build both normal measurement artifacts")
    verify_tree(source, recorded["product"], False)
    verify_tree(source / "ng-gateway-ui", recorded["ui"], True)
    save(directory / "qualified-build.json", terminal)
    return terminal


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("directory", type=Path)
    parser.add_argument("--base", type=Path, help="Frozen source cohort to derive from")
    parser.add_argument("--overlay", type=Path, help="Reviewed receiving-key source replacements")
    args = parser.parse_args()
    if bool(args.base) != bool(args.overlay):
        parser.error("--base and --overlay must be supplied together")
    directory = args.directory.resolve()
    directory.mkdir(mode=0o700, parents=True, exist_ok=False)
    try:
        recorded = freeze(directory, args.base.resolve(strict=True) if args.base else None,
                          args.overlay.resolve(strict=True) if args.overlay else None)
        print("Frozen source " + recorded["product"]["sha256"], flush=True)
        result = build(directory, directory / "source", directory / "cargo-target", recorded)
        print(json.dumps(result["artifacts"], sort_keys=True))
    except (OSError, ValueError, KeyError, TypeError, subprocess.SubprocessError) as error:
        save(directory / "failure.json", {"error": str(error), "at_ns": time.time_ns()})
        sys.exit(str(error))
