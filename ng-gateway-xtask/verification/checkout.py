"""Bind the current workspace and UI to their exact deliverable bytes and executable bits."""
from hashlib import sha256
import json
import os
from pathlib import Path
import stat
import subprocess

from evidence import ROOT, digest

PRIVATE_ROOTS = {".git", ".hermes", ".idea", "target", "roadmap", "data", "logs", "certs", "pki", "plugins", "drivers"}
GENERATED = {"node_modules", ".turbo", ".cache", ".pnpm-store"}


def git(root, *args):
    return subprocess.check_output(["git", "--no-replace-objects", *args], cwd=root, timeout=60)


def identity(value):
    return sha256(json.dumps(value, sort_keys=True, separators=(",", ":")).encode()).hexdigest()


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


def checkout_identity():
    """Bind both dirty working trees, including untracked source, to the current execution."""
    bindings = {}
    for label, root in (("host", ROOT), ("ui", ROOT / "ng-gateway-ui")):
        bindings[label] = {"head": git(root, "rev-parse", "HEAD").decode().strip(),
                           "source_sha256": checkout_digest(root, ui=label == "ui")}
    return bindings
